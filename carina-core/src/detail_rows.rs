//! Output-neutral intermediate representation for plan detail rows.
//!
//! Both CLI and TUI consume `DetailRow` values to render effect details.
//! The shared row builders encapsulate all logic for deciding
//! which rows to show for a given effect, keeping rendering frontends thin.

use std::collections::{BTreeMap, HashMap, HashSet};

use indexmap::IndexMap;

use crate::diff_helpers::{
    compute_map_diff, compute_unchanged_count, list_element_type, map_entry_subtype,
    schema_aware_equal,
};
use crate::differ::{
    AttrComparison, ComparisonContext, LeafProvenance, ReferenceEquality, TypedAttr,
    key_should_enter_patch,
};
use crate::effect::{DeletedInstanceKey, Effect, EffectGeneration};
use crate::explicit::{ExplicitProjection, ProjectedAuthoring};
use crate::non_empty::NonEmptyVec;
use crate::plan::{Plan, ReplaceDisplayInfo};
use crate::provider::{ComparisonResolutionError, HostResult, ProviderRouter};
use crate::provider::{NestedWriteOnlyRecord, PersistedAttributes};
use crate::resource::{
    CanonicalComparisonAttributes, ConcreteValue, DefaultTagKeys, DeferredValue, ResourceId,
    SnapshotValue as Value, pair_list_elements,
};
use crate::schema::{
    CompiledAttributeType as AttributeType, CompiledResourceSchema as ResourceSchema,
    SchemaRegistry, empty_defs_for_schema_walks,
};
use crate::value::{
    PrettyValue, RenderedKey, RenderedValue, is_list_of_maps, render_enum_text, render_other,
    render_string_text, render_value,
};

/// Controls how much detail is shown in plan output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailLevel {
    /// Show all attributes: user-specified, defaults, read-only, and unchanged (dimmed)
    Full,
    /// Show only attributes explicitly specified in .crn file
    Explicit,
    /// Show resource names only (no attributes)
    NamesOnly,
}

/// Historical attribute values prepared exclusively for display.
///
/// The maps are private. Observed history enters only through owner-produced
/// protected observations. A plan alone provides
/// no history, so renderers cannot reconstruct authority from desired values.
///
/// A plan alone cannot construct observed history outside core.
///
/// ```compile_fail,E0624
/// use carina_core::{detail_rows::HistoricalDisplayAttributes, plan::Plan};
/// fn bypass(plan: &Plan) { let _ = HistoricalDisplayAttributes::for_plan(plan); }
/// ```
///
/// Persisted maps cannot override the owner's generation products either.
///
/// ```compile_fail,E0599
/// use carina_core::{detail_rows::HistoricalDisplayAttributes, effect::DeletedInstanceKey, provider::PersistedAttributes};
/// fn bypass(display: &mut HistoricalDisplayAttributes, key: DeletedInstanceKey, raw: &PersistedAttributes) {
///     display.set_delete_from_persisted(key, raw);
/// }
/// ```
///
/// Raw observation maps cannot enter a display boundary.
/// Previously: the raw-map call compiled successfully.
///
/// ```compile_fail,E0599
/// use std::collections::BTreeMap;
/// use carina_core::{detail_rows::HistoricalDisplayAttributes, resource::{ResourceId, SnapshotValue}};
/// fn bypass(display: &mut HistoricalDisplayAttributes, id: ResourceId, raw: BTreeMap<String, SnapshotValue>) {
///     display.set_update_from_provider_and_persisted(id, &raw, None);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct HistoricalDisplayAttributes {
    reads: HashMap<ResourceId, crate::value::ProtectedObservation>,
    updates: HashMap<ResourceId, HistoricalUpdateAttributes>,
    deletes: HashMap<DeletedInstanceKey, HistoricalDeleteAttributes>,
    old_instances: HashMap<DeletedInstanceKey, crate::value::ProtectedObservation>,
    replacements: HashMap<usize, crate::value::ProtectedObservation>,
    deferred: HashMap<DeletedInstanceKey, crate::value::ProtectedObservation>,
    releases: HashMap<ResourceId, Vec<HistoricalListKeyRelease>>,
}

#[derive(Debug, Clone)]
struct HistoricalListKeyRelease {
    attribute: String,
    key_field: String,
    keys: HashSet<String>,
}

#[derive(Debug, Clone)]
struct HistoricalUpdateAttributes {
    attributes: BTreeMap<String, Value>,
    stored_attributes: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone)]
struct HistoricalDeleteAttributes {
    attributes: BTreeMap<String, Value>,
    stored_attributes: Option<BTreeMap<String, Value>>,
    nested_write_only: NestedWriteOnlyRecord,
}

impl HistoricalDisplayAttributes {
    pub(crate) fn read(&self, id: &ResourceId) -> Option<&crate::value::ProtectedObservation> {
        self.reads.get(id)
    }
    /// A display without historical observations.
    pub fn empty() -> Self {
        Self {
            reads: HashMap::new(),
            updates: HashMap::new(),
            deletes: HashMap::new(),
            old_instances: HashMap::new(),
            replacements: HashMap::new(),
            deferred: HashMap::new(),
            releases: HashMap::new(),
        }
    }

    /// Install the complete owner's products for this exact plan. Historical
    /// values cannot be reconstructed from desired inputs at a display boundary.
    pub fn from_observations<S, V: crate::resource::PlanValueKind>(
        plan: &Plan<S, V>,
        observations: &crate::value::ProtectedObservations,
    ) -> Result<Self, crate::value::SerializationError> {
        observations.check_plan(plan)?;
        let mut display = Self::for_plan(plan);
        display.reads = observations.reads().clone();
        display.old_instances = observations.old_instance_history().clone();
        display.replacements = observations.replacement_history().clone();
        display.deferred = observations.deferred_history().clone();
        for effect in plan.effects() {
            if let Effect::Update { to, .. } = effect {
                display.set_update_from_observation(observations.update_from(&to.id)?);
            }
        }
        #[allow(clippy::iter_over_hash_type)]
        // Keyed rebuild: the owner already classified every generation.
        for (key, observation) in observations.deleted() {
            display.set_delete_from_observation(key.clone(), observation)?;
        }
        Ok(display)
    }

    pub(crate) fn reference_records(
        &self,
    ) -> impl Iterator<Item = (&ResourceId, &NestedWriteOnlyRecord)> {
        self.deletes
            .iter()
            .map(|(key, entry)| (key.id(), &entry.nested_write_only))
    }

    pub(crate) fn reference_values(
        &self,
    ) -> impl Iterator<Item = (&ResourceId, &BTreeMap<String, Value>)> {
        self.updates
            .iter()
            .flat_map(|(id, entry)| {
                std::iter::once((id, &entry.attributes))
                    .chain(entry.stored_attributes.as_ref().map(|values| (id, values)))
            })
            .chain(self.deletes.iter().flat_map(|(key, entry)| {
                std::iter::once((key.id(), &entry.attributes)).chain(
                    entry
                        .stored_attributes
                        .as_ref()
                        .map(|values| (key.id(), values)),
                )
            }))
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_planning(plan: &Plan, saved: &crate::provider::LiftedSavedAttrs) -> Self {
        let mut display = Self::for_test_plan(plan);
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: each historical update receives saved attributes by exact resource ID
        for (id, attributes) in &mut display.updates {
            attributes.stored_attributes = saved.get(id).cloned();
        }
        #[allow(clippy::iter_over_hash_type)]
        // keyed rebuild: each historical delete receives saved attributes and metadata by exact key
        for (key, attributes) in &mut display.deletes {
            attributes.stored_attributes = saved.get(key.id()).cloned();
            attributes.nested_write_only = saved.nested_write_only(key.id()).clone();
        }
        display
    }

    /// Start a display with no observed history. Only owner products can add
    /// Update, Delete or replacement history through the typed setters.
    pub(crate) fn for_plan<S, V: crate::resource::PlanValueKind>(plan: &Plan<S, V>) -> Self {
        let mut display = Self {
            reads: HashMap::new(),
            updates: HashMap::new(),
            deletes: HashMap::new(),
            old_instances: HashMap::new(),
            replacements: HashMap::new(),
            deferred: HashMap::new(),
            releases: HashMap::new(),
        };

        for effect in plan.effects() {
            match effect {
                Effect::ReleaseListKeys {
                    id,
                    attribute,
                    key_field,
                    keys,
                } => display
                    .releases
                    .entry(id.as_inner().clone())
                    .or_default()
                    .push(HistoricalListKeyRelease {
                        attribute: attribute.clone(),
                        key_field: key_field.as_str().to_string(),
                        keys: keys.iter().map(|key| key.key().to_string()).collect(),
                    }),
                Effect::Delete {
                    id,
                    identifier,
                    generation,
                    ..
                } => {
                    display.deletes.insert(
                        DeletedInstanceKey::new(
                            id.as_inner().clone(),
                            generation.clone(),
                            identifier.to_string(),
                        ),
                        HistoricalDeleteAttributes {
                            attributes: Default::default(),
                            stored_attributes: None,
                            nested_write_only: NestedWriteOnlyRecord::new(),
                        },
                    );
                }
                Effect::Read { .. }
                | Effect::Create(_)
                | Effect::ResumeCreate { .. }
                | Effect::Update { .. }
                | Effect::Import { .. }
                | Effect::Remove { .. }
                | Effect::Move { .. }
                | Effect::Wait { .. }
                | Effect::DeferredCreate(_)
                | Effect::DeferredReplace(_) => {}
            }
        }

        display
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn for_test_plan<S: Clone, V: crate::resource::PlanValueKind>(plan: &Plan<S, V>) -> Self {
        let observations = crate::value::ObservationState::empty_for_test()
            .protect(crate::value::ObservationInputs::Plan {
                deleted: &std::collections::HashMap::new(),
                plan,
                current: &HashMap::new(),
                reads: crate::data_source_value::ObservedDataSourceReads::empty(),
            })
            .expect("fixture observations bind to the complete plan");
        Self::from_observations(plan, &observations).expect("fixture products belong to this plan")
    }

    /// A display getter exposes a draft containing only protected history.
    /// The admitted execution plan stays private to comparison/dispatch.
    pub(crate) fn protected_plan<S: Clone, V: crate::resource::PlanValueKind>(
        &self,
        plan: &Plan<S, V>,
    ) -> Plan<S, V> {
        let protect_delete = |key: &DeletedInstanceKey, _values: &BTreeMap<String, Value>| {
            self.deferred
                .get(key)
                .map(|observation| observation.display_attributes().clone())
                .unwrap_or_default()
        };
        let mut protected = plan.clone();
        for effect in protected.effects_mut() {
            match effect {
                Effect::Update { from, .. } => {
                    from.attributes = self
                        .update(&from.id)
                        .map(|entry| entry.attributes.clone())
                        .unwrap_or_default();
                }
                Effect::DeferredReplace(payload) => {
                    payload.protect_history_for_display(protect_delete)
                }
                _ => {}
            }
        }
        for old in &mut protected.replacement_inputs.old_instances {
            old.attributes = self
                .old_instances
                .get(&old.instance)
                .map(|observation| observation.display_attributes().clone())
                .unwrap_or_default();
        }
        for metadata in &mut protected.replace_display {
            metadata.previous_attributes = self
                .replacements
                .get(&metadata.delete_idx)
                .map(|observation| observation.display_attributes().clone())
                .unwrap_or_default();
        }
        protected
    }

    fn filter_released(
        &self,
        id: &ResourceId,
        mut attributes: BTreeMap<String, Value>,
    ) -> BTreeMap<String, Value> {
        let Some(releases) = self.releases.get(id) else {
            return attributes;
        };
        for release in releases {
            let Some(Value::Concrete(ConcreteValue::List(elements))) =
                attributes.get_mut(&release.attribute)
            else {
                continue;
            };
            elements.retain(|element| {
                let Value::Concrete(ConcreteValue::Map(fields)) = element else {
                    return true;
                };
                let Some(Value::Concrete(ConcreteValue::String(key))) =
                    fields.get(&release.key_field)
                else {
                    return true;
                };
                !release.keys.contains(key.expose_plaintext())
            });
        }
        attributes
    }

    /// Install the owner's complete protected Update observation.
    pub fn set_update_from_observation(
        &mut self,
        observation: &crate::value::ProtectedObservation,
    ) {
        let id = observation.id().clone();
        let masked = self.filter_released(&id, observation.display_attributes().clone());
        // Keep the stored anchor unfiltered: its list indices must stay
        // aligned with `prev_explicit::ListElements` so projection can still
        // hide server-added defaults. Only the provider/current comparison
        // view drops released keys.
        let stored_attributes = observation
            .persisted_attributes()
            .map(PersistedAttributes::to_values);
        self.updates.insert(
            id,
            HistoricalUpdateAttributes {
                attributes: masked,
                stored_attributes,
            },
        );
    }

    /// Install the owner's protected Delete observation for this exact identity.
    pub fn set_delete_from_observation(
        &mut self,
        key: DeletedInstanceKey,
        observation: &crate::value::ProtectedObservation,
    ) -> Result<(), crate::value::SerializationError> {
        if key.id() != observation.id() {
            return Err(
                crate::value::SerializationError::ObservationIdentityMismatch {
                    expected: Box::new(key.id().clone()),
                    actual: Box::new(observation.id().clone()),
                },
            );
        }
        let masked = observation.display_attributes().clone();
        self.deletes.insert(
            key,
            HistoricalDeleteAttributes {
                attributes: masked,
                stored_attributes: observation
                    .persisted_attributes()
                    .map(PersistedAttributes::to_values),
                nested_write_only: observation.nested_write_only().clone(),
            },
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_update_from_provider_and_persisted(
        &mut self,
        id: ResourceId,
        attributes: &BTreeMap<String, Value>,
        persisted: Option<&PersistedAttributes>,
    ) {
        let state = crate::resource::SnapshotState::existing(id, attributes.clone());
        let mut observation = match persisted {
            Some(persisted) => crate::value::ProtectedObservation::historical(&state, persisted),
            None => crate::value::ProtectedObservation::classified(&state),
        };
        if let Some(previous) = self.updates.get(&state.id) {
            let history = crate::value::ProtectedObservation::classified(
                &crate::resource::SnapshotState::existing(
                    state.id.clone(),
                    previous.attributes.clone(),
                ),
            );
            observation = observation
                .with_history(&history)
                .expect("fixture history uses its update identity");
        }
        self.set_update_from_observation(&observation);
    }
    #[cfg(test)]
    pub(crate) fn set_delete_from_provider_and_persisted(
        &mut self,
        key: DeletedInstanceKey,
        attributes: &BTreeMap<String, Value>,
        persisted: Option<&PersistedAttributes>,
        nested: &NestedWriteOnlyRecord,
    ) {
        let state = crate::resource::SnapshotState::existing(key.id().clone(), attributes.clone());
        let mut observation = match persisted {
            Some(persisted) => crate::value::ProtectedObservation::historical(&state, persisted),
            None => crate::value::ProtectedObservation::classified(&state),
        };
        if let Some(previous) = self.deletes.get(&key) {
            let history = crate::value::ProtectedObservation::classified(
                &crate::resource::SnapshotState::existing(
                    state.id.clone(),
                    previous.attributes.clone(),
                ),
            );
            observation = observation
                .with_history(&history)
                .expect("fixture history uses its delete identity");
        }
        self.set_delete_from_observation(key, &observation.with_nested_write_only(Some(nested)))
            .expect("fixture observation uses its delete key");
    }

    fn update(&self, id: &ResourceId) -> Option<&HistoricalUpdateAttributes> {
        self.updates.get(id)
    }

    fn delete(&self, key: &DeletedInstanceKey) -> Option<&HistoricalDeleteAttributes> {
        self.deletes.get(key)
    }
}

/// Output-neutral representation of a detail row for plan display.
/// Both CLI and TUI consume these to render effect details.
#[derive(Debug, Clone)]
pub enum DetailRow {
    /// Input eligibility cannot yet be decided for this exact desired write slot.
    PendingInput {
        path: crate::schema::InputDiagnosticPath,
        codes: Vec<crate::schema::InputRuleCode>,
    },
    /// A preformatted informational line.
    Text { text: String },
    /// A provider-retained keyed list entry released from authored state.
    ReleasedListKey {
        attribute: String,
        key: String,
        retained_value: RenderedValue,
    },
    /// A normal attribute value (for Create/Delete effects)
    Attribute {
        key: String,
        value: RenderedValue,
        /// If this attribute is a ResourceRef, stores the binding name for navigation
        ref_binding: Option<String>,
        /// Optional annotation (e.g., "# default_tags") shown after the value
        annotation: Option<String>,
    },
    /// An expanded map attribute with per-entry annotations (e.g., tags with default_tags)
    MapExpanded {
        key: String,
        entries: Vec<MapExpandedEntry>,
    },
    /// An attribute whose value is rendered with indentation supplied by the
    /// frontend while the formatting itself remains owned by core.
    PrettyAttribute { key: String, value: PrettyValue },
    /// An attribute that changed (for Update effects)
    Changed {
        key: String,
        old: RenderedValue,
        new: RenderedValue,
    },
    /// An attribute that changed and forces replacement.
    ChangedForcesReplacement {
        key: String,
        old: RenderedValue,
        new: RenderedValue,
    },
    /// A map attribute with key-level diffs.
    MapDiff {
        key: String,
        /// `entries` is `NonEmptyVec`: a Map with no displayable entries
        /// is dropped at the IR builder (#2910).
        entries: NonEmptyVec<MapDiffEntryIR>,
    },
    /// A map attribute with key-level diffs that force replacement.
    MapDiffForcesReplacement {
        key: String,
        /// `entries` is `NonEmptyVec`: a Map with no displayable entries
        /// is dropped at the IR builder (#2910).
        entries: NonEmptyVec<MapDiffEntryIR>,
    },
    /// A list-of-maps diff.
    ListOfMapsDiff {
        key: String,
        /// `block` enforces at least one displayable section (#2910).
        block: NonEmptyListOfMapsBlock,
    },
    /// A list-of-maps diff that forces replacement.
    ListOfMapsDiffForcesReplacement {
        key: String,
        /// `block` enforces at least one displayable section (#2910).
        block: NonEmptyListOfMapsBlock,
    },
    /// A replacement-forcing map whose nested diff has no displayable entries.
    ForceReplaceMapHeader { key: String },
    /// A replacement-forcing list-of-maps whose nested diff has no displayable entries.
    ForceReplaceListOfMapsHeader { key: String },
    /// Per-element `List<String>` diff (#2943).
    StringListDiff {
        key: String,
        unchanged: Vec<RenderedValue>,
        added: Vec<RenderedValue>,
        removed: Vec<RenderedValue>,
    },
    /// Per-element `List<String>` diff that forces replacement.
    StringListDiffForcesReplacement {
        key: String,
        unchanged: Vec<RenderedValue>,
        added: Vec<RenderedValue>,
        removed: Vec<RenderedValue>,
    },
    /// An attribute that was removed (for Update effects)
    Removed { key: String, old: RenderedValue },
    /// An attribute with a schema default value (for Create effects in Full mode)
    Default { key: String, value: RenderedValue },
    /// A read-only attribute (known after apply, for Create effects in Full mode)
    ReadOnly { key: String },
    /// Summary of hidden unchanged attributes (for Update/Replace effects in Full mode)
    HiddenUnchanged { count: usize },
    /// A removed create-only attribute that forces replacement.
    ReplaceRemoved { key: String, old: RenderedValue },
    /// A cascade-triggered create-only attribute (value not yet known)
    ReplaceCascade {
        key: String,
        old: RenderedValue,
        new: RenderedValue,
    },
}

impl crate::resource::DifferEq for DetailRow {
    fn differ_eq(&self, other: &Self) -> bool {
        let variant = |value: &Self| match value {
            Self::PendingInput {
                path: _kind_path,
                codes: _kind_codes,
            } => 0,
            Self::Text { text: _kind_text } => 1,
            Self::ReleasedListKey {
                attribute: _kind_attribute,
                key: _kind_key,
                retained_value: _kind_retained_value,
            } => 2,
            Self::Attribute {
                key: _kind_key,
                value: _kind_value,
                ref_binding: _kind_ref_binding,
                annotation: _kind_annotation,
            } => 3,
            Self::MapExpanded {
                key: _kind_key,
                entries: _kind_entries,
            } => 4,
            Self::PrettyAttribute {
                key: _kind_key,
                value: _kind_value,
            } => 5,
            Self::Changed {
                key: _kind_key,
                old: _kind_old,
                new: _kind_new,
            } => 6,
            Self::ChangedForcesReplacement {
                key: _kind_key,
                old: _kind_old,
                new: _kind_new,
            } => 7,
            Self::MapDiff {
                key: _kind_key,
                entries: _kind_entries,
            } => 8,
            Self::MapDiffForcesReplacement {
                key: _kind_key,
                entries: _kind_entries,
            } => 9,
            Self::ListOfMapsDiff {
                key: _kind_key,
                block: _kind_block,
            } => 10,
            Self::ListOfMapsDiffForcesReplacement {
                key: _kind_key,
                block: _kind_block,
            } => 11,
            Self::ForceReplaceMapHeader { key: _kind_key } => 12,
            Self::ForceReplaceListOfMapsHeader { key: _kind_key } => 13,
            Self::StringListDiff {
                key: _kind_key,
                unchanged: _kind_unchanged,
                added: _kind_added,
                removed: _kind_removed,
            } => 14,
            Self::StringListDiffForcesReplacement {
                key: _kind_key,
                unchanged: _kind_unchanged,
                added: _kind_added,
                removed: _kind_removed,
            } => 15,
            Self::Removed {
                key: _kind_key,
                old: _kind_old,
            } => 16,
            Self::Default {
                key: _kind_key,
                value: _kind_value,
            } => 17,
            Self::ReadOnly { key: _kind_key } => 18,
            Self::HiddenUnchanged { count: _kind_count } => 19,
            Self::ReplaceRemoved {
                key: _kind_key,
                old: _kind_old,
            } => 20,
            Self::ReplaceCascade {
                key: _kind_key,
                old: _kind_old,
                new: _kind_new,
            } => 21,
        };
        if variant(self) != variant(other) {
            return false;
        }
        match self {
            Self::PendingInput {
                path: left_path,
                codes: left_codes,
            } => {
                let Self::PendingInput {
                    path: right_path,
                    codes: right_codes,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_path == right_path && left_codes == right_codes
            }
            Self::Text { text: left_text } => {
                let Self::Text { text: right_text } = other else {
                    unreachable!("matching variants")
                };
                left_text == right_text
            }
            Self::ReleasedListKey {
                attribute: left_attribute,
                key: left_key,
                retained_value: left_retained_value,
            } => {
                let Self::ReleasedListKey {
                    attribute: right_attribute,
                    key: right_key,
                    retained_value: right_retained_value,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_attribute == right_attribute
                    && left_key == right_key
                    && left_retained_value == right_retained_value
            }
            Self::Attribute {
                key: left_key,
                value: left_value,
                ref_binding: left_ref_binding,
                annotation: left_annotation,
            } => {
                let Self::Attribute {
                    key: right_key,
                    value: right_value,
                    ref_binding: right_ref_binding,
                    annotation: right_annotation,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && left_value == right_value
                    && left_ref_binding == right_ref_binding
                    && left_annotation == right_annotation
            }
            Self::MapExpanded {
                key: left_key,
                entries: left_entries,
            } => {
                let Self::MapExpanded {
                    key: right_key,
                    entries: right_entries,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_entries, right_entries)
            }
            Self::PrettyAttribute {
                key: left_key,
                value: left_value,
            } => {
                let Self::PrettyAttribute {
                    key: right_key,
                    value: right_value,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_value, right_value)
            }
            Self::Changed {
                key: left_key,
                old: left_old,
                new: left_new,
            } => {
                let Self::Changed {
                    key: right_key,
                    old: right_old,
                    new: right_new,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key && left_old == right_old && left_new == right_new
            }
            Self::ChangedForcesReplacement {
                key: left_key,
                old: left_old,
                new: left_new,
            } => {
                let Self::ChangedForcesReplacement {
                    key: right_key,
                    old: right_old,
                    new: right_new,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key && left_old == right_old && left_new == right_new
            }
            Self::MapDiff {
                key: left_key,
                entries: left_entries,
            } => {
                let Self::MapDiff {
                    key: right_key,
                    entries: right_entries,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_entries, right_entries)
            }
            Self::MapDiffForcesReplacement {
                key: left_key,
                entries: left_entries,
            } => {
                let Self::MapDiffForcesReplacement {
                    key: right_key,
                    entries: right_entries,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_entries, right_entries)
            }
            Self::ListOfMapsDiff {
                key: left_key,
                block: left_block,
            } => {
                let Self::ListOfMapsDiff {
                    key: right_key,
                    block: right_block,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_block, right_block)
            }
            Self::ListOfMapsDiffForcesReplacement {
                key: left_key,
                block: left_block,
            } => {
                let Self::ListOfMapsDiffForcesReplacement {
                    key: right_key,
                    block: right_block,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_block, right_block)
            }
            Self::ForceReplaceMapHeader { key: left_key } => {
                let Self::ForceReplaceMapHeader { key: right_key } = other else {
                    unreachable!("matching variants")
                };
                left_key == right_key
            }
            Self::ForceReplaceListOfMapsHeader { key: left_key } => {
                let Self::ForceReplaceListOfMapsHeader { key: right_key } = other else {
                    unreachable!("matching variants")
                };
                left_key == right_key
            }
            Self::StringListDiff {
                key: left_key,
                unchanged: left_unchanged,
                added: left_added,
                removed: left_removed,
            } => {
                let Self::StringListDiff {
                    key: right_key,
                    unchanged: right_unchanged,
                    added: right_added,
                    removed: right_removed,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && left_unchanged == right_unchanged
                    && left_added == right_added
                    && left_removed == right_removed
            }
            Self::StringListDiffForcesReplacement {
                key: left_key,
                unchanged: left_unchanged,
                added: left_added,
                removed: left_removed,
            } => {
                let Self::StringListDiffForcesReplacement {
                    key: right_key,
                    unchanged: right_unchanged,
                    added: right_added,
                    removed: right_removed,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && left_unchanged == right_unchanged
                    && left_added == right_added
                    && left_removed == right_removed
            }
            Self::Removed {
                key: left_key,
                old: left_old,
            } => {
                let Self::Removed {
                    key: right_key,
                    old: right_old,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key && left_old == right_old
            }
            Self::Default {
                key: left_key,
                value: left_value,
            } => {
                let Self::Default {
                    key: right_key,
                    value: right_value,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key && left_value == right_value
            }
            Self::ReadOnly { key: left_key } => {
                let Self::ReadOnly { key: right_key } = other else {
                    unreachable!("matching variants")
                };
                left_key == right_key
            }
            Self::HiddenUnchanged { count: left_count } => {
                let Self::HiddenUnchanged { count: right_count } = other else {
                    unreachable!("matching variants")
                };
                left_count == right_count
            }
            Self::ReplaceRemoved {
                key: left_key,
                old: left_old,
            } => {
                let Self::ReplaceRemoved {
                    key: right_key,
                    old: right_old,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key && left_old == right_old
            }
            Self::ReplaceCascade {
                key: left_key,
                old: left_old,
                new: left_new,
            } => {
                let Self::ReplaceCascade {
                    key: right_key,
                    old: right_old,
                    new: right_new,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key && left_old == right_old && left_new == right_new
            }
        }
    }
}

/// A single entry in an expanded map (e.g., tags with default_tags annotation).
///
/// The value retains its structure behind [`PrettyValue`] so frontends can
/// supply their actual indentation without gaining access to the raw value.
#[derive(Debug, Clone)]
pub struct MapExpandedEntry {
    pub key: RenderedKey,
    pub value: PrettyValue,
    /// Optional annotation (e.g., "# default_tags") shown after the value
    pub annotation: Option<String>,
}

impl crate::resource::DifferEq for MapExpandedEntry {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            key: left_key,
            value: left_value,
            annotation: left_annotation,
        } = self;
        let Self {
            key: right_key,
            value: right_value,
            annotation: right_annotation,
        } = other;
        left_key == right_key
            && crate::resource::DifferEq::differ_eq(left_value, right_value)
            && left_annotation == right_annotation
    }
}

/// A map diff entry (key-level diff)
#[derive(Debug, Clone)]
pub enum MapDiffEntryIR {
    Added {
        key: RenderedKey,
        value: RenderedValue,
        /// Optional annotation (e.g., "# default_tags") shown after the value.
        annotation: Option<String>,
    },
    Removed {
        key: RenderedKey,
        value: RenderedValue,
    },
    Changed {
        key: RenderedKey,
        old: RenderedValue,
        new: RenderedValue,
        /// Optional annotation (e.g., "# default_tags") shown after the new value.
        annotation: Option<String>,
    },
    /// Nested map diff: when both old and new values are maps,
    /// recursively compute key-level diffs instead of showing as one-liner.
    /// `entries` is `NonEmptyVec` so renderers do not need to defend
    /// against an empty container header (#2910).
    NestedMapDiff {
        key: RenderedKey,
        entries: NonEmptyVec<MapDiffEntryIR>,
    },
    /// Nested list-of-maps diff: when both old and new values are lists of maps,
    /// show per-item field-level diffs instead of one-liner. `block`'s
    /// constructor enforces "at least one of unchanged/modified/added/removed
    /// is non-empty" (#2910).
    NestedListOfMapsDiff {
        key: RenderedKey,
        block: NonEmptyListOfMapsBlock,
    },
    /// Per-element `List<String>` field diff inside a nested map (#3234).
    /// Mirrors `ListOfMapsDiffField::StringListChanged` but lives at the
    /// map-entry layer so a list-valued struct field (e.g.
    /// `principal.aws`) renders as multi-line `+` / `-` markers instead
    /// of the inline `[A] → [A, B]` form that overflows the terminal.
    StringListChanged {
        key: RenderedKey,
        unchanged: Vec<RenderedValue>,
        added: Vec<RenderedValue>,
        removed: Vec<RenderedValue>,
    },
}

impl crate::resource::DifferEq for MapDiffEntryIR {
    fn differ_eq(&self, other: &Self) -> bool {
        let variant = |value: &Self| match value {
            Self::Added {
                key: _kind_key,
                value: _kind_value,
                annotation: _kind_annotation,
            } => 0,
            Self::Removed {
                key: _kind_key,
                value: _kind_value,
            } => 1,
            Self::Changed {
                key: _kind_key,
                old: _kind_old,
                new: _kind_new,
                annotation: _kind_annotation,
            } => 2,
            Self::NestedMapDiff {
                key: _kind_key,
                entries: _kind_entries,
            } => 3,
            Self::NestedListOfMapsDiff {
                key: _kind_key,
                block: _kind_block,
            } => 4,
            Self::StringListChanged {
                key: _kind_key,
                unchanged: _kind_unchanged,
                added: _kind_added,
                removed: _kind_removed,
            } => 5,
        };
        if variant(self) != variant(other) {
            return false;
        }
        match self {
            Self::Added {
                key: left_key,
                value: left_value,
                annotation: left_annotation,
            } => {
                let Self::Added {
                    key: right_key,
                    value: right_value,
                    annotation: right_annotation,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && left_value == right_value
                    && left_annotation == right_annotation
            }
            Self::Removed {
                key: left_key,
                value: left_value,
            } => {
                let Self::Removed {
                    key: right_key,
                    value: right_value,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key && left_value == right_value
            }
            Self::Changed {
                key: left_key,
                old: left_old,
                new: left_new,
                annotation: left_annotation,
            } => {
                let Self::Changed {
                    key: right_key,
                    old: right_old,
                    new: right_new,
                    annotation: right_annotation,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && left_old == right_old
                    && left_new == right_new
                    && left_annotation == right_annotation
            }
            Self::NestedMapDiff {
                key: left_key,
                entries: left_entries,
            } => {
                let Self::NestedMapDiff {
                    key: right_key,
                    entries: right_entries,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_entries, right_entries)
            }
            Self::NestedListOfMapsDiff {
                key: left_key,
                block: left_block,
            } => {
                let Self::NestedListOfMapsDiff {
                    key: right_key,
                    block: right_block,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_block, right_block)
            }
            Self::StringListChanged {
                key: left_key,
                unchanged: left_unchanged,
                added: left_added,
                removed: left_removed,
            } => {
                let Self::StringListChanged {
                    key: right_key,
                    unchanged: right_unchanged,
                    added: right_added,
                    removed: right_removed,
                } = other
                else {
                    unreachable!("matching variants")
                };
                left_key == right_key
                    && left_unchanged == right_unchanged
                    && left_added == right_added
                    && left_removed == right_removed
            }
        }
    }
}

/// A list-of-maps diff bundle whose constructor refuses the
/// "everything empty" shape (#2910). The IR builder converts via
/// [`NonEmptyListOfMapsBlock::from_parts`] and only pushes the parent
/// row when conversion succeeds, so renderers never see a section
/// header with nothing under it.
#[derive(Debug, Clone)]
pub struct NonEmptyListOfMapsBlock {
    unchanged: Vec<RenderedValue>,
    modified: Vec<ListOfMapsDiffModified>,
    added: Vec<ListOfMapsDiffItem>,
    removed: Vec<ListOfMapsDiffItem>,
}

impl crate::resource::DifferEq for NonEmptyListOfMapsBlock {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            unchanged: left_unchanged,
            modified: left_modified,
            added: left_added,
            removed: left_removed,
        } = self;
        let Self {
            unchanged: right_unchanged,
            modified: right_modified,
            added: right_added,
            removed: right_removed,
        } = other;
        left_unchanged == right_unchanged
            && crate::resource::DifferEq::differ_eq(left_modified, right_modified)
            && crate::resource::DifferEq::differ_eq(left_added, right_added)
            && crate::resource::DifferEq::differ_eq(left_removed, right_removed)
    }
}

impl NonEmptyListOfMapsBlock {
    pub fn from_parts(
        unchanged: Vec<RenderedValue>,
        modified: Vec<ListOfMapsDiffModified>,
        added: Vec<ListOfMapsDiffItem>,
        removed: Vec<ListOfMapsDiffItem>,
    ) -> Option<Self> {
        if unchanged.is_empty() && modified.is_empty() && added.is_empty() && removed.is_empty() {
            None
        } else {
            Some(Self {
                unchanged,
                modified,
                added,
                removed,
            })
        }
    }

    pub fn unchanged(&self) -> &[RenderedValue] {
        &self.unchanged
    }
    pub fn modified(&self) -> &[ListOfMapsDiffModified] {
        &self.modified
    }
    pub fn added(&self) -> &[ListOfMapsDiffItem] {
        &self.added
    }
    pub fn removed(&self) -> &[ListOfMapsDiffItem] {
        &self.removed
    }
}

/// A wholly added or removed item in a list-of-maps diff (#2877).
///
/// Fields retain their structure behind [`PrettyValue`] so renderers can
/// supply their actual indent column without gaining access to raw values.
#[derive(Debug, Clone)]
pub struct ListOfMapsDiffItem {
    /// Map fields in the order they should be rendered (alphabetical).
    pub fields: Vec<(RenderedKey, PrettyValue)>,
}

impl crate::resource::DifferEq for ListOfMapsDiffItem {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            fields: left_fields,
        } = self;
        let Self {
            fields: right_fields,
        } = other;
        crate::resource::DifferEq::differ_eq(left_fields, right_fields)
    }
}

/// Whether a `ListOfMapsDiffItem` is a wholly-added or wholly-removed
/// element. Lives in `carina-core` so both the CLI and TUI renderers can
/// share the discriminant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListOfMapsDiffItemKind {
    Added,
    Removed,
}

/// A modified item in a list-of-maps diff.
///
/// `fields` is `NonEmptyVec`: an item with zero changed fields is by
/// definition unchanged and the IR builder drops it (#2886) rather
/// than synthesize a `~ {}` row. Renderers therefore do not need to
/// guard against an empty `fields` shape.
#[derive(Debug, Clone)]
pub struct ListOfMapsDiffModified {
    pub fields: NonEmptyVec<ListOfMapsDiffField>,
    /// Number of unchanged fields filtered out of `fields`. Set to a
    /// non-zero value only when the build is in `DetailLevel::Full`,
    /// matching the top-level `# (n unchanged attributes hidden)`
    /// convention. Zero in `Explicit` / `NamesOnly`. Renderers should
    /// emit a `# (n unchanged fields hidden)` line when this is > 0.
    pub hidden_unchanged_count: usize,
}

impl crate::resource::DifferEq for ListOfMapsDiffModified {
    fn differ_eq(&self, other: &Self) -> bool {
        let Self {
            fields: left_fields,
            hidden_unchanged_count: left_hidden_unchanged_count,
        } = self;
        let Self {
            fields: right_fields,
            hidden_unchanged_count: right_hidden_unchanged_count,
        } = other;
        crate::resource::DifferEq::differ_eq(left_fields, right_fields)
            && left_hidden_unchanged_count == right_hidden_unchanged_count
    }
}

/// A single field in a modified list-of-maps item
#[derive(Debug, Clone)]
pub enum ListOfMapsDiffField {
    /// Field value changed
    Changed {
        key: RenderedKey,
        old: RenderedValue,
        new: RenderedValue,
    },
    /// Field value is a nested map that changed — show recursive key-level diffs
    NestedMapChanged {
        key: RenderedKey,
        entries: Vec<MapDiffEntryIR>,
    },
    /// Per-element `List<String>` field diff inside a modified
    /// list-of-maps element (#2943).
    StringListChanged {
        key: RenderedKey,
        unchanged: Vec<RenderedValue>,
        added: Vec<RenderedValue>,
        removed: Vec<RenderedValue>,
    },
}

impl crate::resource::DifferEq for ListOfMapsDiffField {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Changed {
                    key: left_key,
                    old: left_old,
                    new: left_new,
                },
                Self::Changed {
                    key: right_key,
                    old: right_old,
                    new: right_new,
                },
            ) => left_key == right_key && left_old == right_old && left_new == right_new,
            (
                Self::NestedMapChanged {
                    key: left_key,
                    entries: left_entries,
                },
                Self::NestedMapChanged {
                    key: right_key,
                    entries: right_entries,
                },
            ) => {
                left_key == right_key
                    && crate::resource::DifferEq::differ_eq(left_entries, right_entries)
            }
            (
                Self::StringListChanged {
                    key: left_key,
                    unchanged: left_unchanged,
                    added: left_added,
                    removed: left_removed,
                },
                Self::StringListChanged {
                    key: right_key,
                    unchanged: right_unchanged,
                    added: right_added,
                    removed: right_removed,
                },
            ) => {
                left_key == right_key
                    && left_unchanged == right_unchanged
                    && left_added == right_added
                    && left_removed == right_removed
            }
            (
                Self::Changed {
                    key: _left_key,
                    old: _left_old,
                    new: _left_new,
                },
                Self::NestedMapChanged {
                    key: _right_key,
                    entries: _right_entries,
                },
            ) => false,
            (
                Self::Changed {
                    key: _left_key,
                    old: _left_old,
                    new: _left_new,
                },
                Self::StringListChanged {
                    key: _right_key,
                    unchanged: _right_unchanged,
                    added: _right_added,
                    removed: _right_removed,
                },
            ) => false,
            (
                Self::NestedMapChanged {
                    key: _left_key,
                    entries: _left_entries,
                },
                Self::Changed {
                    key: _right_key,
                    old: _right_old,
                    new: _right_new,
                },
            ) => false,
            (
                Self::NestedMapChanged {
                    key: _left_key,
                    entries: _left_entries,
                },
                Self::StringListChanged {
                    key: _right_key,
                    unchanged: _right_unchanged,
                    added: _right_added,
                    removed: _right_removed,
                },
            ) => false,
            (
                Self::StringListChanged {
                    key: _left_key,
                    unchanged: _left_unchanged,
                    added: _left_added,
                    removed: _left_removed,
                },
                Self::Changed {
                    key: _right_key,
                    old: _right_old,
                    new: _right_new,
                },
            ) => false,
            (
                Self::StringListChanged {
                    key: _left_key,
                    unchanged: _left_unchanged,
                    added: _left_added,
                    removed: _left_removed,
                },
                Self::NestedMapChanged {
                    key: _right_key,
                    entries: _right_entries,
                },
            ) => false,
        }
    }
}

/// A plan and its display rows, released together by a clean recording pass.
/// The plan is immutable for the entire lifetime of its prepared rows.
///
/// ```compile_fail,E0616
/// use carina_core::detail_rows::PreparedPlanDisplay;
/// fn replace_plan(display: &mut PreparedPlanDisplay) {
///     display.plan = Default::default();
/// }
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::{detail_rows::PreparedPlanDisplay, plan::PlanError};
/// fn mutate_plan(display: &mut PreparedPlanDisplay, error: PlanError) {
///     display.plan().add_error(error);
/// }
/// ```
///
/// ```compile_fail,E0061
/// use carina_core::detail_rows::PreparedPlanDisplay;
/// fn missing_summary(display: &PreparedPlanDisplay) {
///     display.view();
/// }
/// ```
#[derive(Debug)]
pub struct PreparedPlanDisplay {
    plan: crate::classified_plan::ClassifiedPlan,
    effects: crate::plan_tree::DisplayEffects<crate::resource::ModuleSource>,
    historical: HistoricalDisplayAttributes,
    detail: DetailLevel,
    rows: BTreeMap<usize, Vec<DetailRow>>,
}

impl PreparedPlanDisplay {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build(
        plan: std::sync::Arc<crate::classified_plan::ClassifiedPlan>,
        historical: HistoricalDisplayAttributes,
        detail: DetailLevel,
        registry: &SchemaRegistry,
        explicit: &HashMap<ResourceId, crate::explicit::ExplicitFieldsView>,
        provider: &ProviderRouter,
        references: &crate::references::ResolvedReferences,
    ) -> HostResult<Self> {
        let replacements = plan
            .execution_plan()
            .replace_display_info()
            .map(|info| (info.create_idx, info))
            .collect::<HashMap<_, _>>();
        let mut rows = {
            plan.actions()
                .indexed()
                .map(|(index, _action)| {
                    let effect = plan
                        .execution_action_effect(index)
                        .expect("classified action index");
                    let mut rows = if let (Effect::Create(to), Some(replacement)) =
                        (effect, replacements.get(&index))
                    {
                        build_replace_detail_rows_from_display(
                            plan.execution_plan(),
                            to,
                            *replacement,
                            &historical,
                            Some(registry),
                            detail,
                            explicit.get(&to.id),
                            provider,
                            DetailComparisons::Planning(references),
                        )
                    } else {
                        build_detail_rows_by_instance(
                            effect,
                            Some(registry),
                            detail,
                            &historical,
                            Some(explicit),
                            provider,
                            DetailComparisons::Planning(references),
                        )
                    }?;
                    rows.extend(plan.pending_rows(index).iter().cloned());
                    Ok((index, rows))
                })
                .collect::<HostResult<BTreeMap<_, _>>>()?
        };
        for (index, operation) in plan.deferred_child_display_ops().indexed() {
            rows.insert(
                index,
                build_detail_rows_by_instance(
                    &operation.display_effect::<crate::resource::ModuleSource>(),
                    Some(registry),
                    detail,
                    &historical,
                    Some(explicit),
                    provider,
                    DetailComparisons::Planning(references),
                )?,
            );
        }
        let protected_plan = plan.with_history(&historical);
        let effects = crate::plan_tree::DisplayEffects::for_plan(&protected_plan);
        Ok(Self {
            effects,
            plan: protected_plan,
            historical,
            detail,
            rows,
        })
    }

    pub fn plan(&self) -> &crate::classified_plan::ClassifiedPlan {
        &self.plan
    }

    pub fn detail(&self) -> DetailLevel {
        self.detail
    }

    pub fn view(&self, other_changes: OtherChanges) -> PlanDisplay<'_> {
        PlanDisplay {
            plan: &self.plan,
            protected_plan: DisplayPlan::Borrowed(&self.plan),
            effects: DisplayEffectList::Borrowed(&self.effects),
            deferred_child_ops: self.plan.deferred_child_display_ops(),
            historical: &self.historical,
            other_changes,
            rows: DisplayRows::Prepared {
                detail: self.detail,
                rows: &self.rows,
            },
        }
    }
}

/// Planning display requires the exact witness returned with the plan. Saved
/// effects already record their decisions and never repeat reference equality.
#[derive(Debug, Clone, Copy)]
pub enum DetailComparisons<'a> {
    Planning(&'a crate::references::ResolvedReferences),
    RecordedEffects,
}

/// Whether the command summary contains changes besides completed plan-time reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtherChanges {
    Present,
    Absent,
}

/// Raw admitted plans cannot bypass read classification:
///
/// ```compile_fail,E0308
/// use carina_core::{detail_rows::{PlanDisplay, HistoricalDisplayAttributes, DetailComparisons, OtherChanges}, plan::AdmittedPlan};
/// fn raw(plan: &AdmittedPlan, history: &HistoricalDisplayAttributes) {
///     PlanDisplay::unprepared(plan, history, DetailComparisons::RecordedEffects, OtherChanges::Absent);
/// }
/// ```
///
/// The command's change summary must be supplied even for an unprepared view:
///
/// ```compile_fail,E0061
/// use carina_core::{classified_plan::ClassifiedPlan, detail_rows::{PlanDisplay, HistoricalDisplayAttributes, DetailComparisons}};
/// fn missing_summary(plan: &ClassifiedPlan, history: &HistoricalDisplayAttributes) {
///     PlanDisplay::unprepared(plan, history, DetailComparisons::RecordedEffects);
/// }
/// ```
///
/// Read-only display input. Prepared rows can enter this view only through
/// their owning [`PreparedPlanDisplay`], so they cannot be paired with another
/// plan, even one with the same number of effects.
pub struct PlanDisplay<
    'a,
    S = crate::resource::ModuleSource,
    V: crate::resource::PlanValueKind = crate::resource::NoPlaceholder,
> {
    plan: &'a crate::classified_plan::ClassifiedPlan<S, V>,
    protected_plan: DisplayPlan<'a, S, V>,
    effects: DisplayEffectList<'a, S, V>,
    deferred_child_ops: crate::classified_plan::DeferredChildDisplayOps<'a, V>,
    historical: &'a HistoricalDisplayAttributes,
    other_changes: OtherChanges,
    rows: DisplayRows<'a>,
}

enum DisplayPlan<'a, S, V: crate::resource::PlanValueKind> {
    Borrowed(&'a crate::classified_plan::ClassifiedPlan<S, V>),
    Owned(Box<crate::classified_plan::ClassifiedPlan<S, V>>),
}

enum DisplayEffectList<'a, S, V: crate::resource::PlanValueKind> {
    Borrowed(&'a crate::plan_tree::DisplayEffects<S, V>),
    Owned(crate::plan_tree::DisplayEffects<S, V>),
}

enum DisplayRows<'a> {
    Prepared {
        detail: DetailLevel,
        rows: &'a BTreeMap<usize, Vec<DetailRow>>,
    },
    Build(DetailComparisons<'a>),
}

/// A state inventory is not a plan. Its existing read-shaped rows keep their
/// established tree and count without claiming an apply-time read outcome.
pub struct StateInventoryDisplay {
    pub rows: Vec<StateInventoryRow>,
}

pub struct StateInventoryRow {
    pub resource_type: String,
    pub name: String,
    pub details: Vec<DetailRow>,
    pub children: Vec<usize>,
    pub parent: Option<usize>,
    pub depth: usize,
}

impl StateInventoryDisplay {
    pub fn new<S, V: crate::resource::PlanValueKind>(
        plan: &crate::plan::AdmittedPlan<S, V>,
    ) -> HostResult<Self> {
        let graph = crate::plan_tree::build_raw_dependency_graph(plan);
        let (roots, dependents) = crate::plan_tree::single_parent_tree_from_graph(&graph);
        let mut parents = vec![None; plan.effects().len()];
        let mut depths = vec![0; plan.effects().len()];
        let mut stack = roots
            .into_iter()
            .map(|index| (index, 0))
            .collect::<Vec<_>>();
        while let Some((index, depth)) = stack.pop() {
            depths[index] = depth;
            for &child in dependents.get(&index).into_iter().flatten() {
                parents[child] = Some(index);
                stack.push((child, depth + 1));
            }
        }
        let mut rows = Vec::new();
        for (index, effect) in plan.effects().iter().enumerate() {
            let Effect::Read { resource } = effect else {
                return Err(crate::provider::HostError::invalid_input(
                    "state inventory requires observation rows",
                ));
            };
            let view = effect
                .as_resource_ref()
                .expect("inventory read has a resource view");
            let parent_binding = parents[index]
                .and_then(|parent| plan.effects()[parent].binding_address())
                .map(|binding| binding.into_owned());
            let name = resource
                .binding
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    crate::plan_tree::extract_compact_hint(
                        view,
                        parent_binding.as_ref().map(|binding| binding.as_str()),
                    )
                    .map(|hint| format!("({hint})"))
                    .unwrap_or_else(|| resource.id.identity_display().to_string())
                });
            rows.push(StateInventoryRow {
                resource_type: resource.id.display_type(),
                name,
                details: build_create_rows(
                    &resource.attributes,
                    &DefaultTagKeys::default(),
                    None,
                    DetailLevel::Full,
                ),
                children: dependents.get(&index).cloned().unwrap_or_default(),
                parent: parents[index],
                depth: depths[index],
            });
        }
        Ok(Self { rows })
    }

    pub fn summary(&self) -> crate::plan::PlanSummary {
        crate::plan::PlanSummary {
            read: self.rows.len(),
            create: 0,
            update: 0,
            replace: 0,
            delete: 0,
            deferred: Vec::new(),
            import: 0,
            remove: 0,
            moved: 0,
            release: 0,
            wait: 0,
        }
    }
}

impl<'a, S, V: crate::resource::PlanValueKind> PlanDisplay<'a, S, V> {
    /// A saved plan or a test comparison that builds its rows on demand.
    /// This constructor cannot accept prepared rows.
    pub fn unprepared(
        plan: &'a crate::classified_plan::ClassifiedPlan<S, V>,
        historical: &'a HistoricalDisplayAttributes,
        comparisons: DetailComparisons<'a>,
        other_changes: OtherChanges,
    ) -> Self
    where
        S: Clone,
    {
        let protected_plan = plan.with_history(historical);
        let effects = crate::plan_tree::DisplayEffects::for_plan(&protected_plan);
        Self {
            plan,
            protected_plan: DisplayPlan::Owned(Box::new(protected_plan)),
            effects: DisplayEffectList::Owned(effects),
            deferred_child_ops: plan.deferred_child_display_ops(),
            historical,
            other_changes,
            rows: DisplayRows::Build(comparisons),
        }
    }

    pub fn has_changes(&self) -> bool {
        self.other_changes == OtherChanges::Present
    }

    pub fn plan(&self) -> &crate::classified_plan::ClassifiedPlan<S, V> {
        match &self.protected_plan {
            DisplayPlan::Borrowed(plan) => plan,
            DisplayPlan::Owned(plan) => plan,
        }
    }

    pub fn actions(&self) -> &crate::classified_plan::PlanActions<S, V> {
        match &self.effects {
            DisplayEffectList::Borrowed(effects) => effects.actions(),
            DisplayEffectList::Owned(effects) => effects.actions(),
        }
    }

    pub fn detail_rows(
        &self,
        index: usize,
        detail: DetailLevel,
        registry: Option<&SchemaRegistry>,
        explicit: Option<&HashMap<ResourceId, crate::explicit::ExplicitFieldsView>>,
        provider: &ProviderRouter,
    ) -> HostResult<std::borrow::Cow<'a, [DetailRow]>> {
        if detail == DetailLevel::NamesOnly {
            return Ok(std::borrow::Cow::Borrowed(&[]));
        }
        let comparisons = match &self.rows {
            DisplayRows::Prepared {
                detail: prepared_detail,
                rows,
            } => {
                if detail != *prepared_detail {
                    return Err(crate::provider::HostError::invalid_input(
                        "display detail differs from the prepared request",
                    ));
                }
                return rows
                    .get(&index)
                    .map(|rows| std::borrow::Cow::Borrowed(rows.as_slice()))
                    .ok_or_else(|| {
                        crate::provider::HostError::invalid_input(
                            "prepared display has no rows for this effect index",
                        )
                    });
            }
            DisplayRows::Build(comparisons) => *comparisons,
        };
        let child_effect = self
            .deferred_child_ops
            .get(index)
            .map(crate::effect::DeferredChildOp::display_effect::<S>);
        let effect = self
            .plan
            .execution_action_effect(index)
            .or(child_effect.as_ref())
            .ok_or_else(|| {
                crate::provider::HostError::invalid_input("plan has no effect at this index")
            })?;
        let replacement = self
            .plan
            .execution_plan()
            .replace_display_info()
            .find(|info| info.create_idx == index);
        let rows = if let (Effect::Create(to), Some(replacement)) = (effect, replacement) {
            build_replace_detail_rows_from_display(
                self.plan.execution_plan(),
                to,
                replacement,
                self.historical,
                registry,
                detail,
                explicit.and_then(|map| map.get(&to.id)),
                provider,
                comparisons,
            )?
        } else {
            build_detail_rows_by_instance(
                effect,
                registry,
                detail,
                self.historical,
                explicit,
                provider,
                comparisons,
            )?
        };
        Ok(std::borrow::Cow::Owned(rows))
    }
}

/// Build detail rows for an effect using delete attributes keyed by resource
/// id plus generation.
pub(crate) fn build_detail_rows_by_instance<S, V: crate::resource::PlanValueKind>(
    effect: &Effect<S, V>,
    registry: Option<&SchemaRegistry>,
    detail: DetailLevel,
    historical_attributes: &HistoricalDisplayAttributes,
    prev_explicit: Option<&HashMap<ResourceId, crate::explicit::ExplicitFieldsView>>,
    provider: &ProviderRouter,
    comparisons: DetailComparisons<'_>,
) -> HostResult<Vec<DetailRow>> {
    if detail == DetailLevel::NamesOnly {
        return Ok(Vec::new());
    }

    let rendered_changes = std::cell::RefCell::new(crate::differ::RenderedChanges::new());
    // carina#3181: `Effect` payloads are typestate structs — the
    // managed variants carry `Resource`, `Read` carries a
    // `DataSource`. Schema lookup routes through the matching
    // `get_for` / `get_for_data_source` registry method.
    let mut rows = match effect {
        Effect::Create(r) | Effect::ResumeCreate { resource: r, .. } => {
            let schema = registry
                .and_then(|registry| registry.get_for(r))
                .map(|schema| schema.schema().as_schema());
            build_create_rows(&r.attributes, &r.default_tag_keys, schema, detail)
        }
        Effect::Update {
            from,
            to,
            changed_attributes,
            ..
        } => {
            let explicit = prev_explicit.and_then(|map| map.get(&to.id));
            let Some(historical) = historical_attributes.update(&from.id) else {
                return Ok(Vec::new());
            };
            let registry = registry.ok_or_else(|| {
                ComparisonResolutionError::MissingResourceSchema { id: to.id.clone() }
            })?;
            let resolved = provider.comparison_for(registry, &to.id)?;
            let raw_comparison = CanonicalComparisonAttributes::canonicalize(
                from.attributes.clone(),
                resolved.owner_schema().schema().as_schema(),
            );
            match comparisons {
                DetailComparisons::Planning(references) => {
                    resolved
                        .context()
                        .with_references(references, &to.id, |comparison| {
                            build_update_rows(
                                historical,
                                &raw_comparison,
                                to,
                                changed_attributes,
                                Some(resolved.owner_schema().schema().as_schema()),
                                detail,
                                explicit,
                                comparison.tracking_rows(&rendered_changes),
                                false,
                            )
                        })?
                }
                DetailComparisons::RecordedEffects => {
                    resolved.context().with_recorded_effects(|comparison| {
                        build_update_rows(
                            historical,
                            &raw_comparison,
                            to,
                            changed_attributes,
                            Some(resolved.owner_schema().schema().as_schema()),
                            detail,
                            explicit,
                            comparison,
                            true,
                        )
                    })?
                }
            }
        }
        Effect::Delete {
            id,
            identifier,
            generation,
            ..
        } => build_delete_rows(id, identifier.as_str(), generation, historical_attributes),
        Effect::Read { resource } => {
            let schema = registry
                .and_then(|registry| registry.get_for_data_source(resource))
                .map(|schema| schema.schema().as_schema());
            build_create_rows(
                &resource.attributes,
                &DefaultTagKeys::default(),
                schema,
                detail,
            )
        }
        Effect::Import { identifier, .. } => {
            // Keep deferred identifier expressions visible in plan details.
            // `format_import_identifier` prints concrete identifiers bare
            // and falls back to the structured canonical value formatter
            // shape only for the deferred / interpolation case.
            vec![DetailRow::Attribute {
                key: "id".to_string(),
                value: render_other(crate::effect::format_import_identifier(identifier)),
                ref_binding: None,
                annotation: None,
            }]
        }
        Effect::ReleaseListKeys {
            attribute, keys, ..
        } => keys
            .iter()
            .map(|key| DetailRow::ReleasedListKey {
                attribute: attribute.clone(),
                key: key.key().to_string(),
                retained_value: render_value(key.retained_value()),
            })
            .collect(),
        Effect::Remove { .. }
        | Effect::Move { .. }
        | Effect::Wait { .. }
        | Effect::DeferredCreate(_)
        | Effect::DeferredReplace(_) => Vec::new(),
    };
    if let DetailComparisons::Planning(references) = comparisons
        && matches!(effect, Effect::Update { .. })
    {
        append_dangling_reference_notes(
            &mut rows,
            references,
            effect.resource_id(),
            &rendered_changes.into_inner(),
        );
    }
    Ok(rows)
}

fn append_dangling_reference_notes(
    rows: &mut Vec<DetailRow>,
    references: &crate::references::ResolvedReferences,
    resource: &ResourceId,
    changed: &crate::differ::RenderedChanges,
) {
    rows.extend(
        references
            .dangling_references(resource)
            .filter(|reference| {
                changed.contains(&(reference.side, reference.path.clone()))
                    || (reference.side == crate::references::ReferenceSide::Saved
                        && changed.iter().any(|(_, path)| path == &reference.path))
            })
            .map(|reference| DetailRow::Text {
                text: format!(
                    "{}: {} reference no longer resolves",
                    reference.path,
                    reference.side.label()
                ),
            }),
    );
}

/// Build the TUI-only identifier fallback for a delete whose normal detail
/// rows are empty.
///
/// Taking the typed effect keeps arbitrary text from being promoted into a
/// [`RenderedValue`] by downstream renderers. Callers remain responsible for
/// deciding whether their display surface should show this fallback.
pub fn delete_identifier_fallback_row<S, V: crate::resource::PlanValueKind>(
    effect: &Effect<S, V>,
) -> Option<DetailRow> {
    let Effect::Delete { identifier, .. } = effect else {
        return None;
    };
    Some(DetailRow::Attribute {
        key: "identifier".to_string(),
        value: render_other(identifier.to_string()),
        ref_binding: None,
        annotation: None,
    })
}

pub fn action_delete_identifier_fallback_row<S: Clone, V: crate::resource::PlanValueKind>(
    action: &crate::classified_plan::PlanAction<S, V>,
) -> Option<DetailRow> {
    delete_identifier_fallback_row(&action.to_effect())
}

pub(crate) fn completed_read_rows<P: crate::resource::StateValueLeaf>(
    inputs: &IndexMap<String, crate::resource::Value<P>>,
    observation: &crate::value::ProtectedObservation,
    detail: DetailLevel,
) -> Vec<DetailRow> {
    if detail == DetailLevel::NamesOnly {
        return Vec::new();
    }
    let mut rows = build_create_rows(inputs, &DefaultTagKeys::default(), None, detail);
    let outputs: IndexMap<_, _> = observation
        .display_attributes()
        .iter()
        .filter(|(key, _value)| !inputs.contains_key(*key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    rows.extend(build_create_rows(
        &outputs,
        &DefaultTagKeys::default(),
        None,
        detail,
    ));
    rows
}

fn build_create_rows<P: crate::resource::StateValueLeaf>(
    attributes: &IndexMap<String, crate::resource::Value<P>>,
    default_tag_keys: &DefaultTagKeys,
    schema: Option<&ResourceSchema>,
    detail: DetailLevel,
) -> Vec<DetailRow> {
    let attributes: IndexMap<_, _> = attributes
        .iter()
        .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value)))
        .collect();
    let mut rows = Vec::new();

    let mut keys: Vec<_> = attributes.keys().collect();
    keys.sort();

    for key in &keys {
        let value = &attributes[*key];
        // Expand tags map into individual rows with default_tags annotation
        if key.as_str() == "tags"
            && !default_tag_keys.is_empty()
            && let Value::Concrete(ConcreteValue::Map(map)) = value
        {
            rows.push(build_expanded_tags_row(map, default_tag_keys));
            continue;
        }
        // `Value::Concrete(ConcreteValue::List)` (any element type) goes through PrettyAttribute so
        // `PrettyValue::render` can apply its 80-col threshold and YAML-style
        // vertical layout. `Value::Concrete(ConcreteValue::Map)` keeps the existing MapExpanded path
        // because that variant carries per-entry annotation slots that
        // PrettyAttribute does not represent (used by tags/default_tags).
        if let Value::Concrete(ConcreteValue::List(_)) = value {
            rows.push(DetailRow::PrettyAttribute {
                key: key.to_string(),
                value: PrettyValue::new(value.clone()),
            });
        } else if let Value::Concrete(ConcreteValue::Map(map)) = value {
            rows.push(build_expanded_map_row(key, map));
        } else {
            let ref_binding = match value {
                Value::Deferred(DeferredValue::ResourceRef { path }) => {
                    Some(path.binding().to_string())
                }
                _ => None,
            };
            rows.push(DetailRow::Attribute {
                key: key.to_string(),
                value: render_value(value),
                ref_binding,
                annotation: None,
            });
        }
    }

    // In Full mode, show defaults and read-only attributes
    if detail == DetailLevel::Full
        && let Some(schema) = schema
    {
        let user_keys: HashSet<&str> = keys.iter().map(|k| k.as_str()).collect();

        for (attr, formatted) in schema.compute_default_attrs(&user_keys) {
            rows.push(DetailRow::Default {
                key: attr,
                value: formatted,
            });
        }

        for attr in schema.compute_read_only_attrs(&user_keys) {
            rows.push(DetailRow::ReadOnly { key: attr });
        }
    }

    rows
}

/// Build a `DetailRow::MapExpanded` for a map attribute (no annotations).
fn build_expanded_map_row(key: &str, map: &IndexMap<String, Value>) -> DetailRow {
    let mut keys: Vec<_> = map.keys().collect();
    keys.sort();
    let entries = keys
        .into_iter()
        .map(|k| MapExpandedEntry {
            key: RenderedKey::from_raw(k),
            value: PrettyValue::new(map[k].clone()),
            annotation: None,
        })
        .collect();
    DetailRow::MapExpanded {
        key: key.to_string(),
        entries,
    }
}

/// Build a `DetailRow::MapExpanded` for tags with `default_tags` annotations.
fn build_expanded_tags_row(
    map: &IndexMap<String, Value>,
    default_tag_keys: &DefaultTagKeys,
) -> DetailRow {
    let mut keys: Vec<_> = map.keys().collect();
    keys.sort();
    let entries = keys
        .into_iter()
        .map(|key| {
            let value = &map[key];
            let annotation = default_tag_annotation(default_tag_keys, key);
            MapExpandedEntry {
                key: RenderedKey::from_raw(key),
                value: PrettyValue::new(value.clone()),
                annotation,
            }
        })
        .collect();
    DetailRow::MapExpanded {
        key: "tags".to_string(),
        entries,
    }
}

fn default_tag_annotation(default_tag_keys: &DefaultTagKeys, key: &str) -> Option<String> {
    default_tag_keys
        .contains(key)
        .then(|| "# default_tags".to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_update_rows<S, D, R: ReferenceEquality, V: crate::resource::PlanValueKind>(
    historical: &HistoricalUpdateAttributes,
    raw_comparison: &CanonicalComparisonAttributes,
    to: &crate::resource::Resource<S, V, crate::resource::AbsoluteBindingAddress, D>,
    changed_attributes: &[String],
    schema: Option<&ResourceSchema>,
    detail: DetailLevel,
    explicit: Option<&crate::explicit::ExplicitFieldsView>,
    comparison: ComparisonContext<'_, R>,
    recorded_effects: bool,
) -> Vec<DetailRow> {
    let mut rows = Vec::new();
    let from_attributes = match schema {
        Some(schema) => {
            CanonicalComparisonAttributes::canonicalize(historical.attributes.clone(), schema)
        }
        None => CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(historical.attributes.clone()),
        ),
    };
    let stored_attributes = historical
        .stored_attributes
        .clone()
        .map(|attributes| match schema {
            Some(schema) => CanonicalComparisonAttributes::canonicalize(attributes, schema),
            None => CanonicalComparisonAttributes::from_unschematized(
                crate::resource::UnschematizedComparisonAttributes::new(attributes),
            ),
        });
    let comparison_attributes = match schema {
        Some(schema) => {
            CanonicalComparisonAttributes::canonicalize(to.resolved_attributes(), schema)
        }
        None => CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(to.resolved_attributes()),
        ),
    };
    let verdict_inputs = to.resolved_ignore_changes.mask_comparison_attributes(
        &comparison_attributes,
        raw_comparison,
        stored_attributes.as_ref(),
        schema,
    );
    let verdict_projection = project_from_attrs(&verdict_inputs, explicit, schema, comparison);
    let change_verdict =
        attribute_change_verdict(&verdict_inputs, &verdict_projection, schema, comparison);
    let masked = to.resolved_ignore_changes.mask_comparison_attributes(
        &comparison_attributes,
        &from_attributes,
        stored_attributes.as_ref(),
        schema,
    );
    let fully_masked_attributes =
        masked.fully_masked_attribute_count(&comparison_attributes, &from_attributes);
    let comparison_attributes = masked.desired();
    let from_attributes = masked.current();
    let defs = schema
        .map(|s| &s.defs)
        .unwrap_or(empty_defs_for_schema_walks());
    let projected = project_from_attrs(&masked, explicit, schema, comparison);
    let from_attrs_projected = projected.attributes();
    let comparison = comparison.with_left_origins(&projected.origins);

    let attr_rows = build_attribute_diff_rows(
        to,
        comparison_attributes,
        AttributeDiffContext::for_update(
            from_attributes,
            from_attrs_projected,
            schema,
            defs,
            detail,
            changed_attributes,
            comparison,
        )
        .with_explicit(Some(&projected.authoring))
        .with_change_verdict(&change_verdict)
        .with_recorded_effects(recorded_effects),
    );
    rows.extend(attr_rows.rows);

    // Show removed attributes (in changed_attributes but not in to).
    // Use the projected map so we don't surface unauthored leaves as
    // removals (refs awscc#206).
    let mut removed_keys: Vec<_> = changed_attributes
        .iter()
        .filter(|key| !to.attributes.contains_key(key.as_str()))
        .collect();
    removed_keys.sort();
    for key in removed_keys {
        if let Some(old_value) = from_attrs_projected.get(key.as_str()) {
            let attr_type = schema
                .and_then(|s| s.attributes.get(key.as_str()))
                .map(|a| &a.attr_type);
            rows.push(build_removed_attr_row(
                key, old_value, attr_type, defs, detail, comparison,
            ));
        }
    }

    // In Full mode, show count of unchanged attributes hidden
    if detail == DetailLevel::Full {
        let unchanged_count = compute_unchanged_count(
            from_attrs_projected,
            comparison_attributes,
            None,
            schema,
            &comparison,
        ) + attr_rows.effectively_unchanged
            + fully_masked_attributes;
        if unchanged_count > 0 {
            rows.push(DetailRow::HiddenUnchanged {
                count: unchanged_count,
            });
        }
    }

    rows
}

struct AttributeDiffRows {
    rows: Vec<DetailRow>,
    effectively_unchanged: usize,
}

fn changed_row(
    key: String,
    old: RenderedValue,
    new: RenderedValue,
    forces_replacement: bool,
) -> DetailRow {
    if forces_replacement {
        DetailRow::ChangedForcesReplacement { key, old, new }
    } else {
        DetailRow::Changed { key, old, new }
    }
}

fn map_diff_row(
    key: String,
    entries: NonEmptyVec<MapDiffEntryIR>,
    forces_replacement: bool,
) -> DetailRow {
    if forces_replacement {
        DetailRow::MapDiffForcesReplacement { key, entries }
    } else {
        DetailRow::MapDiff { key, entries }
    }
}

fn list_of_maps_diff_row(
    key: String,
    block: NonEmptyListOfMapsBlock,
    forces_replacement: bool,
) -> DetailRow {
    if forces_replacement {
        DetailRow::ListOfMapsDiffForcesReplacement { key, block }
    } else {
        DetailRow::ListOfMapsDiff { key, block }
    }
}

fn string_list_diff_row(
    key: String,
    unchanged: Vec<RenderedValue>,
    added: Vec<RenderedValue>,
    removed: Vec<RenderedValue>,
    forces_replacement: bool,
) -> DetailRow {
    if forces_replacement {
        DetailRow::StringListDiffForcesReplacement {
            key,
            unchanged,
            added,
            removed,
        }
    } else {
        DetailRow::StringListDiff {
            key,
            unchanged,
            added,
            removed,
        }
    }
}

type AttributeChangeVerdict<'a> = dyn Fn(&str, LeafProvenance<'_>, &Value, bool) -> bool + 'a;

struct AttributeDiffContext<'a, R: ReferenceEquality> {
    from_attrs_raw: &'a CanonicalComparisonAttributes,
    from_attrs_projected: &'a CanonicalComparisonAttributes,
    schema: Option<&'a ResourceSchema>,
    defs: &'a std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    leaf_provenance: DetailLeafProvenance<'a>,
    forces_replacement_keys: Option<&'a HashSet<&'a str>>,
    cascade_ref_hints: &'a [(String, String)],
    explicit: Option<&'a ProjectedAuthoring>,
    comparison: ComparisonContext<'a, R>,
    recorded_effects: bool,
    change_verdict: Option<&'a AttributeChangeVerdict<'a>>,
}

#[derive(Clone, Copy)]
enum DetailLeafProvenance<'a> {
    DecidedByPlan(&'a [String]),
    Recorded(&'a NestedWriteOnlyRecord),
}

struct ReplacementDiffContext<'a> {
    nested_write_only: &'a NestedWriteOnlyRecord,
    forces_replacement_keys: &'a HashSet<&'a str>,
    cascade_ref_hints: &'a [(String, String)],
}

impl<'a, R: ReferenceEquality> AttributeDiffContext<'a, R> {
    fn for_update(
        from_attrs_raw: &'a CanonicalComparisonAttributes,
        from_attrs_projected: &'a CanonicalComparisonAttributes,
        schema: Option<&'a ResourceSchema>,
        defs: &'a std::collections::BTreeMap<String, AttributeType>,
        detail: DetailLevel,
        changed_attribute_keys: &'a [String],
        comparison: ComparisonContext<'a, R>,
    ) -> Self {
        Self {
            from_attrs_raw,
            from_attrs_projected,
            schema,
            defs,
            detail,
            leaf_provenance: DetailLeafProvenance::DecidedByPlan(changed_attribute_keys),
            forces_replacement_keys: None,
            cascade_ref_hints: &[],
            explicit: None,
            comparison,
            recorded_effects: false,
            change_verdict: None,
        }
    }

    fn for_replace(
        from_attrs_raw: &'a CanonicalComparisonAttributes,
        from_attrs_projected: &'a CanonicalComparisonAttributes,
        schema: Option<&'a ResourceSchema>,
        defs: &'a std::collections::BTreeMap<String, AttributeType>,
        detail: DetailLevel,
        replacement: ReplacementDiffContext<'a>,
        comparison: ComparisonContext<'a, R>,
    ) -> Self {
        Self {
            from_attrs_raw,
            from_attrs_projected,
            schema,
            defs,
            detail,
            leaf_provenance: DetailLeafProvenance::Recorded(replacement.nested_write_only),
            forces_replacement_keys: Some(replacement.forces_replacement_keys),
            cascade_ref_hints: replacement.cascade_ref_hints,
            explicit: None,
            comparison,
            recorded_effects: false,
            change_verdict: None,
        }
    }

    fn with_change_verdict(mut self, verdict: &'a AttributeChangeVerdict<'a>) -> Self {
        self.change_verdict = Some(verdict);
        self
    }

    fn with_recorded_effects(mut self, recorded_effects: bool) -> Self {
        self.recorded_effects = recorded_effects;
        self
    }

    fn with_explicit(mut self, explicit: Option<&'a ProjectedAuthoring>) -> Self {
        self.explicit = explicit;
        self
    }

    fn is_whole_value_authored(&self, key: &str) -> bool {
        is_whole_value(self.explicit_for_key(key))
    }

    fn payload_key_is_changed(&self, key: &str) -> bool {
        match self.leaf_provenance {
            DetailLeafProvenance::DecidedByPlan(keys) => keys.iter().any(|changed| changed == key),
            DetailLeafProvenance::Recorded(_) => self
                .forces_replacement_keys
                .is_some_and(|keys| keys.contains(key)),
        }
    }

    fn leaf_provenance(&self, key: &str) -> LeafProvenance<'_> {
        match self.leaf_provenance {
            DetailLeafProvenance::DecidedByPlan(keys) => LeafProvenance::DecidedByPlan {
                key_changed: keys.iter().any(|changed| changed == key),
            },
            DetailLeafProvenance::Recorded(record) => LeafProvenance::Recorded(record.get(key)),
        }
    }

    fn explicit_for_key(&self, key: &str) -> Option<&'a ProjectedAuthoring> {
        explicit_child(self.explicit, key)
    }
}

fn explicit_child<'a>(
    explicit: Option<&'a ProjectedAuthoring>,
    key: &str,
) -> Option<&'a ProjectedAuthoring> {
    match explicit {
        Some(ProjectedAuthoring::Struct { children }) => children.get(key),
        Some(
            ProjectedAuthoring::Opaque
            | ProjectedAuthoring::WholeList
            | ProjectedAuthoring::LegacyList { .. }
            | ProjectedAuthoring::AlignedList { .. }
            | ProjectedAuthoring::UnalignedList,
        )
        | None => None,
    }
}

fn explicit_list_element(
    explicit: Option<&ProjectedAuthoring>,
    projected_index: usize,
) -> Option<&ProjectedAuthoring> {
    match explicit {
        Some(ProjectedAuthoring::AlignedList { elements }) => elements.get(projected_index),
        Some(ProjectedAuthoring::LegacyList { element }) => Some(element),
        Some(
            ProjectedAuthoring::Opaque
            | ProjectedAuthoring::Struct { .. }
            | ProjectedAuthoring::WholeList
            | ProjectedAuthoring::UnalignedList,
        )
        | None => None,
    }
}

fn is_whole_value(explicit: Option<&ProjectedAuthoring>) -> bool {
    matches!(explicit, Some(ProjectedAuthoring::WholeList))
}

fn project_from_attrs<R: ReferenceEquality>(
    masked: &crate::resource::MaskedComparisonAttributes,
    explicit: Option<&crate::explicit::ExplicitFieldsView>,
    schema: Option<&ResourceSchema>,
    comparison: ComparisonContext<'_, R>,
) -> crate::explicit::ProjectedAttributes {
    match explicit {
        Some(explicit) => {
            ExplicitProjection::for_desired(masked, explicit, schema, &comparison).current()
        }
        None => crate::explicit::ProjectedAttributes::unprojected(masked.current().clone(), None),
    }
}

/// Renderers receive a decision, never the unredacted comparison operands.
fn attribute_change_verdict<'a, R: ReferenceEquality + 'a>(
    masked: &'a crate::resource::MaskedComparisonAttributes,
    projected: &'a crate::explicit::ProjectedAttributes,
    schema: Option<&'a ResourceSchema>,
    comparison: ComparisonContext<'a, R>,
) -> impl Fn(&str, LeafProvenance<'_>, &Value, bool) -> bool + 'a {
    move |key, provenance, fallback, forces_replacement| {
        let comparison = comparison.with_left_origins(&projected.origins);
        let from = projected.attributes().get(key).or_else(|| {
            forces_replacement
                .then(|| masked.current().get(key))
                .flatten()
        });
        let attr_type = schema
            .and_then(|schema| schema.attributes.get(key))
            .map(|attribute| &attribute.attr_type);
        let defs = schema
            .map(|schema| &schema.defs)
            .unwrap_or(empty_defs_for_schema_walks());
        key_should_enter_patch(
            key,
            schema,
            provenance,
            AttrComparison {
                from,
                to: masked.desired().get(key).unwrap_or(fallback),
                saved: None,
                type_info: attr_type.map(|attr_type| TypedAttr { attr_type, defs }),
            },
            &comparison.at_path(key),
        )
    }
}

fn build_attribute_diff_rows<S, D, R: ReferenceEquality, V: crate::resource::PlanValueKind>(
    to: &crate::resource::Resource<S, V, crate::resource::AbsoluteBindingAddress, D>,
    to_attributes: &CanonicalComparisonAttributes,
    ctx: AttributeDiffContext<'_, R>,
) -> AttributeDiffRows {
    let payload_attributes: IndexMap<_, _> = to
        .attributes
        .iter()
        .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value)))
        .collect();
    let mut rows = Vec::new();

    let mut keys: Vec<_> = to_attributes.keys().cloned().collect();
    keys.extend(
        payload_attributes
            .keys()
            .filter(|key| {
                !to_attributes.contains_key(key) && ctx.payload_key_is_changed(key.as_str())
            })
            .cloned(),
    );
    keys.sort();
    keys.dedup();

    // Attributes where `semantically_equal` reported a diff but the
    // per-shape builder produced no display rows. Two shapes today:
    // list-of-maps whose only diff was an upstream-injected key the IR
    // dropped (#2886), and Map whose only entries were empty nested
    // sections recursively suppressed (#2910). Counted into the
    // trailing unchanged-attributes summary so the final tally still
    // adds up.
    let mut effectively_unchanged: usize = 0;

    for key in keys {
        let payload_only = !to_attributes.contains_key(&key);
        let new_value = to_attributes
            .get(&key)
            .or_else(|| payload_attributes.get(&key))
            .expect("display keys come from a desired value view");
        // Look up `old_value` from the projected map so MapDiff /
        // ListOfMapsDiff rows don't surface server-side default leaves
        // the user never authored (refs awscc#206). The same value the
        // unchanged-count computation below uses, kept consistent so a
        // field that's "unchanged after projection" is also "unchanged
        // for display".
        let forces_replacement = ctx
            .forces_replacement_keys
            .is_some_and(|keys| keys.contains(key.as_str()));
        let old_value = ctx.from_attrs_projected.get(&key).or_else(|| {
            // A forcing key can be absent from the authoring projection (for
            // example, a legacy replacement record). Fall back to raw only in
            // that case; when projection retained the key, keep its nested
            // server-added fields/elements filtered for replacement display.
            if forces_replacement {
                ctx.from_attrs_raw.get(&key)
            } else {
                None
            }
        });
        if forces_replacement
            && let Some((_, hint)) = ctx
                .cascade_ref_hints
                .iter()
                .find(|(attribute, _)| attribute == &key)
        {
            rows.push(DetailRow::ReplaceCascade {
                key: key.clone(),
                old: old_value
                    .map(render_value)
                    .unwrap_or_else(|| render_other("(none)")),
                new: render_other(hint.clone()),
            });
            continue;
        }
        let attr_type = ctx
            .schema
            .and_then(|s| s.attributes.get(key.as_str()))
            .map(|a| &a.attr_type);
        // Keep the raw verdict only for the hidden-unchanged accounting below.
        let comparison = ctx.comparison.at_path(&key);
        let ctx = AttributeDiffContext { comparison, ..ctx };
        let raw_is_same = old_value
            .map(|old| schema_aware_equal(old, new_value, attr_type, ctx.defs, &ctx.comparison))
            .unwrap_or(false);
        // Recorded effects own the change decision. Count retained but byte-different
        // inputs as hidden unchanged values without inventing additional rows.
        if ctx.recorded_effects
            && let DetailLeafProvenance::DecidedByPlan(changed) = ctx.leaf_provenance
            && !changed.contains(&key)
        {
            if !raw_is_same
                && (old_value.is_some()
                    || ctx
                        .schema
                        .is_some_and(|schema| schema.write_only_bearing(&key)))
            {
                effectively_unchanged += 1;
            }
            continue;
        }
        let type_info = attr_type.map(|attr_type| TypedAttr {
            attr_type,
            defs: ctx.defs,
        });
        let is_same = !match ctx.change_verdict {
            Some(verdict) => verdict(
                &key,
                ctx.leaf_provenance(&key),
                new_value,
                forces_replacement,
            ),
            None => key_should_enter_patch(
                &key,
                ctx.schema,
                ctx.leaf_provenance(&key),
                AttrComparison {
                    from: old_value,
                    to: new_value,
                    saved: None,
                    type_info,
                },
                &ctx.comparison,
            ),
        };

        if is_same {
            if !raw_is_same {
                effectively_unchanged += 1;
            }
            if forces_replacement {
                let old_str = old_value
                    .map(render_value)
                    .unwrap_or_else(|| render_other("(none)"));
                let new_str = ctx
                    .cascade_ref_hints
                    .iter()
                    .find(|(attr, _)| attr == &key)
                    .map(|(_, hint)| render_other(hint.clone()))
                    .unwrap_or_else(|| render_value(new_value));
                rows.push(DetailRow::ReplaceCascade {
                    key: key.to_string(),
                    old: old_str,
                    new: new_str,
                });
            }
            continue;
        }

        if payload_only {
            ctx.comparison
                .rendered_change(old_value, Some(new_value), attr_type, ctx.defs);
            let old = old_value
                .map(render_value)
                .unwrap_or_else(|| render_other("(none)"));
            rows.push(changed_row(
                key,
                old,
                render_value(new_value),
                forces_replacement,
            ));
            continue;
        }

        // An attribute-level WholeList means the entire value is authoritative.
        // This is the carried-list ambiguity fallback: using
        // element-level display pairing here could hide the pending removal
        // behind the same guessed identity the state record intentionally
        // refused to claim.
        if ctx.is_whole_value_authored(&key) && is_list_of_maps(new_value) {
            ctx.comparison
                .rendered_change(old_value, Some(new_value), attr_type, ctx.defs);
            let old = old_value
                .map(render_value)
                .unwrap_or_else(|| render_other("(none)"));
            rows.push(changed_row(
                key.to_string(),
                old,
                render_value(new_value),
                forces_replacement,
            ));
            continue;
        }

        if is_list_of_maps(new_value) {
            match build_list_of_maps_diff_row(
                &key,
                old_value,
                new_value,
                attr_type,
                &ctx,
                forces_replacement,
            ) {
                Some(row) => rows.push(row),
                None if forces_replacement => rows.push(DetailRow::ForceReplaceListOfMapsHeader {
                    key: key.to_string(),
                }),
                None => effectively_unchanged += 1,
            }
        } else if should_render_as_map_diff(old_value, new_value) {
            match build_map_diff_row(
                &key,
                old_value,
                new_value,
                attr_type,
                ctx.defs,
                ctx.detail,
                forces_replacement,
                (key == "tags").then_some(&to.default_tag_keys),
                ctx.explicit_for_key(&key),
                ctx.comparison,
            ) {
                Some(row) => rows.push(row),
                None if forces_replacement => rows.push(DetailRow::ForceReplaceMapHeader {
                    key: key.to_string(),
                }),
                None => effectively_unchanged += 1,
            }
        } else if let Some(diff) =
            compute_string_list_change(old_value, new_value, attr_type, ctx.defs)
        {
            diff.record_rows(old_value, new_value, attr_type, ctx.defs, &ctx.comparison);
            rows.push(string_list_diff_row(
                key.to_string(),
                diff.unchanged,
                diff.added,
                diff.removed,
                forces_replacement,
            ));
        } else {
            let old_str = old_value
                .map(render_value)
                .unwrap_or_else(|| render_other("(none)"));
            let new_str = render_value(new_value);
            // carina#3258: if the attribute's two sides render
            // identically, `~ key: X → X` is a lie — the upstream
            // differ flagged the attribute as changed but the display
            // layer collapses both sides to the same string (commonly
            // a value-shape mismatch like `StringList` vs
            // `List<String>` that the renderer cannot draw). Fold
            // into the hidden-unchanged tally instead. Sibling guards
            // live in `compute_map_diff_entries` and
            // `compute_list_of_maps_diff_parts` below.
            //
            // Skip the guard when either side contains a secret:
            // `format_value` collapses every secret to the literal
            // `"(secret)"`, so display equality is meaningless and
            // suppression would hide a real secret rotation.
            if !forces_replacement
                && old_str.plain() == new_str.plain()
                && old_value.is_none_or(|v| !crate::value::contains_secret(v))
                && !crate::value::contains_secret(new_value)
            {
                effectively_unchanged += 1;
                continue;
            }
            ctx.comparison
                .rendered_change(old_value, Some(new_value), attr_type, ctx.defs);
            rows.push(changed_row(
                key.to_string(),
                old_str,
                new_str,
                forces_replacement,
            ));
        }
    }

    AttributeDiffRows {
        rows,
        effectively_unchanged,
    }
}

/// Build replacement detail rows for a decomposed Create/Delete replacement.
///
/// Phase 4 stores replacement display metadata separately from the Create
/// effect. This helper owns the delete-index lookup so every renderer consumes
/// the same masked historical view rather than reconstructing that lookup.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_replace_detail_rows_from_display<S, D, V: crate::resource::PlanValueKind>(
    plan: &Plan<S, V>,
    to: &crate::resource::Resource<S, V, crate::resource::AbsoluteBindingAddress, D>,
    replacement: ReplaceDisplayInfo<'_>,
    historical_display: &HistoricalDisplayAttributes,
    registry: Option<&SchemaRegistry>,
    detail: DetailLevel,
    explicit: Option<&crate::explicit::ExplicitFieldsView>,
    provider: &ProviderRouter,
    comparisons: DetailComparisons<'_>,
) -> HostResult<Vec<DetailRow>> {
    let Some(Effect::Delete {
        id,
        identifier,
        generation,
        ..
    }) = plan.effects().get(replacement.delete_idx)
    else {
        return Ok(Vec::new());
    };
    let key = DeletedInstanceKey::new(
        id.as_inner().clone(),
        generation.clone(),
        identifier.to_string(),
    );
    let Some(historical_attributes) = historical_display.delete(&key) else {
        return Ok(Vec::new());
    };
    let registry = registry
        .ok_or_else(|| ComparisonResolutionError::MissingResourceSchema { id: to.id.clone() })?;
    let resolved = provider.comparison_for(registry, &to.id)?;
    let schema = resolved.owner_schema().schema().as_schema();
    let comparison_attributes =
        CanonicalComparisonAttributes::canonicalize(to.resolved_attributes(), schema);
    let raw_comparison = CanonicalComparisonAttributes::canonicalize(
        replacement.previous_attributes.clone(),
        schema,
    );
    let rendered_changes = std::cell::RefCell::new(crate::differ::RenderedChanges::new());
    let mut rows = match comparisons {
        DetailComparisons::Planning(references) => {
            resolved
                .context()
                .with_references(references, &to.id, |comparison| {
                    build_replace_rows_from_attributes(
                        &historical_attributes.attributes,
                        &raw_comparison,
                        historical_attributes.stored_attributes.as_ref(),
                        &historical_attributes.nested_write_only,
                        to,
                        &comparison_attributes,
                        replacement.changed_create_only,
                        replacement.cascade_ref_hints,
                        Some(schema),
                        detail,
                        explicit,
                        comparison.tracking_rows(&rendered_changes),
                    )
                })?
        }
        DetailComparisons::RecordedEffects => {
            resolved.context().with_recorded_effects(|comparison| {
                build_replace_rows_from_attributes(
                    &historical_attributes.attributes,
                    &raw_comparison,
                    historical_attributes.stored_attributes.as_ref(),
                    &historical_attributes.nested_write_only,
                    to,
                    &comparison_attributes,
                    replacement.changed_create_only,
                    replacement.cascade_ref_hints,
                    Some(schema),
                    detail,
                    explicit,
                    comparison,
                )
            })?
        }
    };
    if let DetailComparisons::Planning(references) = comparisons {
        append_dangling_reference_notes(
            &mut rows,
            references,
            &to.id,
            &rendered_changes.into_inner(),
        );
    }
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
fn build_replace_rows_from_attributes<
    S,
    D,
    R: ReferenceEquality,
    V: crate::resource::PlanValueKind,
>(
    previous_attributes: &BTreeMap<String, Value>,
    raw_comparison: &CanonicalComparisonAttributes,
    stored_attributes: Option<&BTreeMap<String, Value>>,
    nested_write_only: &NestedWriteOnlyRecord,
    to: &crate::resource::Resource<S, V, crate::resource::AbsoluteBindingAddress, D>,
    comparison_attributes: &CanonicalComparisonAttributes,
    changed_create_only: &[String],
    cascade_ref_hints: &[(String, String)],
    schema: Option<&ResourceSchema>,
    detail: DetailLevel,
    explicit: Option<&crate::explicit::ExplicitFieldsView>,
    comparison: ComparisonContext<'_, R>,
) -> Vec<DetailRow> {
    let mut rows = Vec::new();
    let defs = schema
        .map(|s| &s.defs)
        .unwrap_or(empty_defs_for_schema_walks());
    let previous_attributes = match schema {
        Some(schema) => {
            CanonicalComparisonAttributes::canonicalize(previous_attributes.clone(), schema)
        }
        None => CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(previous_attributes.clone()),
        ),
    };
    let stored_attributes = stored_attributes.cloned().map(|attributes| match schema {
        Some(schema) => CanonicalComparisonAttributes::canonicalize(attributes, schema),
        None => CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(attributes),
        ),
    });
    let verdict_inputs = to.resolved_ignore_changes.mask_comparison_attributes(
        comparison_attributes,
        raw_comparison,
        stored_attributes.as_ref(),
        schema,
    );
    let verdict_projection = project_from_attrs(&verdict_inputs, explicit, schema, comparison);
    let change_verdict =
        attribute_change_verdict(&verdict_inputs, &verdict_projection, schema, comparison);
    let masked = to.resolved_ignore_changes.mask_comparison_attributes(
        comparison_attributes,
        &previous_attributes,
        stored_attributes.as_ref(),
        schema,
    );
    let fully_masked_attributes =
        masked.fully_masked_attribute_count(comparison_attributes, &previous_attributes);
    let comparison_attributes = masked.desired();
    let previous_attributes = masked.current();
    let projected = project_from_attrs(&masked, explicit, schema, comparison);
    let from_attrs_projected = projected.attributes();
    let comparison = comparison.with_left_origins(&projected.origins);
    let force_keys: HashSet<&str> = changed_create_only.iter().map(|s| s.as_str()).collect();

    let attr_rows = build_attribute_diff_rows(
        to,
        comparison_attributes,
        AttributeDiffContext::for_replace(
            previous_attributes,
            from_attrs_projected,
            schema,
            defs,
            detail,
            ReplacementDiffContext {
                nested_write_only,
                forces_replacement_keys: &force_keys,
                cascade_ref_hints,
            },
            comparison,
        )
        .with_explicit(Some(&projected.authoring))
        .with_change_verdict(&change_verdict),
    );
    rows.extend(attr_rows.rows);

    // Show removed create-only attributes.
    let mut removed_force_keys: Vec<_> = changed_create_only
        .iter()
        .filter(|key| !to.attributes.contains_key(key.as_str()))
        .collect();
    removed_force_keys.sort();
    for key in removed_force_keys {
        let old_value = previous_attributes.get(key.as_str());
        let attr_type = schema
            .and_then(|s| s.attributes.get(key.as_str()))
            .map(|a| &a.attr_type);
        rows.push(build_replace_removed_row(
            key, old_value, attr_type, defs, detail, comparison,
        ));
    }

    let mut removed_non_force_keys: Vec<_> = from_attrs_projected
        .keys()
        .filter(|key| {
            !to.attributes.contains_key(key.as_str()) && !force_keys.contains(key.as_str())
        })
        .collect();
    removed_non_force_keys.sort();
    for key in removed_non_force_keys {
        if let Some(old_value) = from_attrs_projected.get(key.as_str()) {
            let attr_type = schema
                .and_then(|s| s.attributes.get(key.as_str()))
                .map(|a| &a.attr_type);
            rows.push(build_removed_attr_row(
                key, old_value, attr_type, defs, detail, comparison,
            ));
        }
    }

    // In Full mode, show count of unchanged attributes hidden.
    if detail == DetailLevel::Full {
        let unchanged_count = compute_unchanged_count(
            from_attrs_projected,
            comparison_attributes,
            Some(&force_keys),
            schema,
            &comparison,
        ) + attr_rows.effectively_unchanged
            + fully_masked_attributes;
        if unchanged_count > 0 {
            rows.push(DetailRow::HiddenUnchanged {
                count: unchanged_count,
            });
        }
    }

    rows
}

fn build_replace_removed_row<R: ReferenceEquality>(
    key: &str,
    old_value: Option<&Value>,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    comparison: ComparisonContext<'_, R>,
) -> DetailRow {
    let Some(old_value) = old_value else {
        return DetailRow::ReplaceRemoved {
            key: key.to_string(),
            old: render_other("(none)"),
        };
    };

    if let Some(DetailRow::MapDiff { entries, .. }) = build_map_removed_row(key, old_value) {
        return DetailRow::MapDiffForcesReplacement {
            key: key.to_string(),
            entries,
        };
    }

    if is_list_of_maps(old_value) {
        let empty_list = Value::Concrete(ConcreteValue::List(Vec::new()));
        let (unchanged, modified, added, removed) = compute_list_of_maps_diff_parts(
            Some(old_value),
            &empty_list,
            attr_type,
            defs,
            detail,
            comparison,
        );
        if let Some(block) =
            NonEmptyListOfMapsBlock::from_parts(unchanged, modified, added, removed)
        {
            return DetailRow::ListOfMapsDiffForcesReplacement {
                key: key.to_string(),
                block,
            };
        }
    }

    DetailRow::ReplaceRemoved {
        key: key.to_string(),
        old: render_value(old_value),
    }
}

fn build_removed_attr_row<R: ReferenceEquality>(
    key: &str,
    old_value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    comparison: ComparisonContext<'_, R>,
) -> DetailRow {
    if let Some(row) = build_map_removed_row(key, old_value) {
        return row;
    }

    if is_list_of_maps(old_value) {
        let empty_list = Value::Concrete(ConcreteValue::List(Vec::new()));
        let (unchanged, modified, added, removed) = compute_list_of_maps_diff_parts(
            Some(old_value),
            &empty_list,
            attr_type,
            defs,
            detail,
            comparison,
        );
        if let Some(block) =
            NonEmptyListOfMapsBlock::from_parts(unchanged, modified, added, removed)
        {
            return DetailRow::ListOfMapsDiff {
                key: key.to_string(),
                block,
            };
        }
    }

    DetailRow::Removed {
        key: key.to_string(),
        old: render_value(old_value),
    }
}

fn build_delete_rows(
    id: &ResourceId,
    identifier: &str,
    generation: &EffectGeneration,
    historical_attributes: &HistoricalDisplayAttributes,
) -> Vec<DetailRow> {
    let mut rows = Vec::new();

    let key = DeletedInstanceKey::new(id.clone(), generation.clone(), identifier.to_string());
    if let Some(historical) = historical_attributes.delete(&key) {
        let attrs = &historical.attributes;
        let mut keys: Vec<_> = attrs.keys().collect();
        keys.sort();
        for key in keys {
            let value = &attrs[key];
            // Route lists through PrettyAttribute so `PrettyValue::render`
            // applies its 80-col threshold and YAML-style vertical layout,
            // mirroring `build_create_rows`. Without this, a list-of-maps
            // like `domain_validation_options` renders on one long,
            // unreadable line (the Delete path was asymmetric with Create).
            if let Value::Concrete(ConcreteValue::List(_)) = value {
                rows.push(DetailRow::PrettyAttribute {
                    key: key.to_string(),
                    value: PrettyValue::new(value.clone()),
                });
            } else if let Value::Concrete(ConcreteValue::Map(map)) = value {
                rows.push(build_expanded_map_row(key, map));
            } else {
                let ref_binding = match value {
                    Value::Deferred(DeferredValue::ResourceRef { path }) => {
                        Some(path.binding().to_string())
                    }
                    _ => None,
                };
                rows.push(DetailRow::Attribute {
                    key: key.to_string(),
                    value: render_value(value),
                    ref_binding,
                    annotation: None,
                });
            }
        }
    }

    rows
}

/// Build a `DetailRow::MapDiff` whose entries are all `Removed`,
/// mirroring the addition-direction path that emits all-`Added`
/// entries when an attribute appears for the first time (#2936).
///
/// Returns `None` when `old_value` is not a `Map`, or when the map
/// is empty (single inline `tags: {} → (removed)` rendering is fine
/// at that size). The caller falls through to the inline
/// `DetailRow::Removed` form in both cases. Used by `build_update_rows`
/// to fix #2939, where a multi-key map dropped from a resource used
/// to render inline on one overflowing line.
fn build_map_removed_row(key: &str, old_value: &Value) -> Option<DetailRow> {
    let Value::Concrete(ConcreteValue::Map(old_map)) = old_value else {
        return None;
    };
    if old_map.is_empty() {
        return None;
    }
    let mut sorted_keys: Vec<&String> = old_map.keys().collect();
    sorted_keys.sort();
    let entries: Vec<MapDiffEntryIR> = sorted_keys
        .into_iter()
        .map(|k| MapDiffEntryIR::Removed {
            key: RenderedKey::from_raw(k),
            value: render_value(&old_map[k]),
        })
        .collect();
    let entries = NonEmptyVec::from_vec(entries)?;
    Some(DetailRow::MapDiff {
        key: key.to_string(),
        entries,
    })
}

/// Returns `None` when `compute_map_diff_entries` filters every entry
/// (#2910), so the caller can fold the attribute into the trailing
/// `# (n unchanged attributes hidden)` count — same shape as
/// `build_list_of_maps_diff_row` (#2886).
/// When `default_tag_keys` is `Some`, top-level `Added` and `Changed` entries
/// whose key is in the set receive the `# default_tags` annotation; `Removed`
/// and nested entries never do.
#[allow(clippy::too_many_arguments)]
fn build_map_diff_row<R: ReferenceEquality>(
    key: &str,
    old_value: Option<&Value>,
    new_value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    forces_replacement: bool,
    default_tag_keys: Option<&DefaultTagKeys>,
    explicit: Option<&ProjectedAuthoring>,
    comparison: ComparisonContext<'_, R>,
) -> Option<DetailRow> {
    let mut entries = compute_map_diff_entries_with_explicit(
        old_value, new_value, attr_type, defs, detail, explicit, comparison,
    );
    if let Some(default_tag_keys) = default_tag_keys {
        for entry in &mut entries {
            match entry {
                MapDiffEntryIR::Added {
                    key, annotation, ..
                }
                | MapDiffEntryIR::Changed {
                    key, annotation, ..
                } => {
                    *annotation = default_tag_annotation(default_tag_keys, key.raw());
                }
                MapDiffEntryIR::Removed { .. }
                | MapDiffEntryIR::NestedMapDiff { .. }
                | MapDiffEntryIR::NestedListOfMapsDiff { .. }
                | MapDiffEntryIR::StringListChanged { .. } => {}
            }
        }
    }
    let entries = NonEmptyVec::from_vec(entries)?;
    Some(map_diff_row(key.to_string(), entries, forces_replacement))
}

#[cfg(test)]
fn compute_map_diff_entries<R: ReferenceEquality>(
    old_value: Option<&Value>,
    new_value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    comparison: ComparisonContext<'_, R>,
) -> Vec<MapDiffEntryIR> {
    compute_map_diff_entries_with_explicit(
        old_value, new_value, attr_type, defs, detail, None, comparison,
    )
}

fn compute_map_diff_entries_with_explicit<R: ReferenceEquality>(
    old_value: Option<&Value>,
    new_value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    explicit: Option<&ProjectedAuthoring>,
    comparison: ComparisonContext<'_, R>,
) -> Vec<MapDiffEntryIR> {
    let new_map = match new_value {
        Value::Concrete(ConcreteValue::Map(m)) => m,
        _ => return Vec::new(),
    };
    let old_map = match old_value {
        Some(Value::Concrete(ConcreteValue::Map(m))) => m,
        _ => {
            let empty: IndexMap<String, Value> = IndexMap::new();
            let diff = compute_map_diff(&empty, new_map);
            return diff
                .added
                .iter()
                .map(|entry| MapDiffEntryIR::Added {
                    key: RenderedKey::from_raw(&entry.key),
                    value: render_value(&entry.value),
                    annotation: None,
                })
                .collect();
        }
    };

    let diff = compute_map_diff(old_map, new_map);
    let mut entries = Vec::new();

    for item in diff.iter_by_key() {
        match item {
            crate::diff_helpers::MapDiffItem::Changed(e) => {
                let paths = comparison.entry_paths(&e.key, attr_type, defs);
                let comparison = comparison.at_paths(&paths);
                let entry_type = map_entry_subtype(attr_type, &e.key, defs);
                let entry_explicit = explicit_child(explicit, &e.key);
                // Site 5 (carina#3073): `compute_map_diff` flagged this
                // entry as changed via schema-blind `semantically_equal`.
                // For a scalar/leaf entry, re-test schema-aware: an
                // enum-equal leaf (`EnumIdentifier("allow")` vs
                // `String("Allow")`) is not a real change — skip its
                // phantom row. Containers (nested Map / list-of-maps)
                // are not filtered here; they recurse and self-filter
                // below. (No `entry_type.is_some()` guard: with no
                // type, `schema_aware_equal` is `semantically_equal`,
                // which `compute_map_diff` already used to classify
                // this entry as changed, so the branch is never taken.)
                let is_recursed_container =
                    matches!(&e.new_value, Value::Concrete(ConcreteValue::Map(_)))
                        || is_list_of_maps(&e.new_value);
                if !is_recursed_container
                    && schema_aware_equal(&e.old_value, &e.new_value, entry_type, defs, &comparison)
                {
                    continue;
                }
                if is_whole_value(entry_explicit) && is_list_of_maps(&e.new_value) {
                    comparison.rendered_change(
                        Some(&e.old_value),
                        Some(&e.new_value),
                        entry_type,
                        defs,
                    );
                    entries.push(MapDiffEntryIR::Changed {
                        key: RenderedKey::from_raw(&e.key),
                        old: render_value(&e.old_value),
                        new: render_value(&e.new_value),
                        annotation: None,
                    });
                    continue;
                }
                // If both old and new are maps, recursively diff
                if matches!(&e.old_value, Value::Concrete(ConcreteValue::Map(_)))
                    && matches!(&e.new_value, Value::Concrete(ConcreteValue::Map(_)))
                {
                    let nested = compute_map_diff_entries_with_explicit(
                        Some(&e.old_value),
                        &e.new_value,
                        entry_type,
                        defs,
                        detail,
                        entry_explicit,
                        comparison,
                    );
                    // #2910: `from_vec` returns None for the all-empty
                    // recursive case (every grandchild was itself
                    // suppressed). Skip pushing so the parent header
                    // never renders empty.
                    if let Some(entries_nev) = NonEmptyVec::from_vec(nested) {
                        entries.push(MapDiffEntryIR::NestedMapDiff {
                            key: RenderedKey::from_raw(&e.key),
                            entries: entries_nev,
                        });
                    }
                } else if is_list_of_maps(&e.new_value) {
                    // List-of-maps: compute per-item field-level diffs
                    let (_, modified, added, removed) =
                        compute_list_of_maps_diff_parts_with_explicit(
                            Some(&e.old_value),
                            &e.new_value,
                            entry_type,
                            defs,
                            detail,
                            entry_explicit,
                            comparison,
                        );
                    // #2910: `from_parts` returns None when every
                    // paired element was dropped per #2886 and there
                    // are no wholly-added / wholly-removed elements
                    // either.
                    if let Some(block) =
                        NonEmptyListOfMapsBlock::from_parts(Vec::new(), modified, added, removed)
                    {
                        entries.push(MapDiffEntryIR::NestedListOfMapsDiff {
                            key: RenderedKey::from_raw(&e.key),
                            block,
                        });
                    }
                } else if let Some(diff) =
                    compute_string_list_change(Some(&e.old_value), &e.new_value, entry_type, defs)
                {
                    // #3234: see MapDiffEntryIR::StringListChanged docs.
                    diff.record_rows(
                        Some(&e.old_value),
                        &e.new_value,
                        entry_type,
                        defs,
                        &comparison,
                    );
                    entries.push(MapDiffEntryIR::StringListChanged {
                        key: RenderedKey::from_raw(&e.key),
                        unchanged: diff.unchanged,
                        added: diff.added,
                        removed: diff.removed,
                    });
                } else {
                    let old_s = render_value(&e.old_value);
                    let new_s = render_value(&e.new_value);
                    // carina#3258: see the renderer-truth note in
                    // `build_update_rows` (including the secret
                    // bypass). Map-level hidden counts roll up at the
                    // attribute level, so silently dropping the entry
                    // (matching the schema-aware leaf-skip arm above)
                    // is the correct behavior here.
                    if old_s.plain() == new_s.plain()
                        && !crate::value::contains_secret(&e.old_value)
                        && !crate::value::contains_secret(&e.new_value)
                    {
                        continue;
                    }
                    comparison.rendered_change(
                        Some(&e.old_value),
                        Some(&e.new_value),
                        entry_type,
                        defs,
                    );
                    entries.push(MapDiffEntryIR::Changed {
                        key: RenderedKey::from_raw(&e.key),
                        old: old_s,
                        new: new_s,
                        annotation: None,
                    });
                }
            }
            crate::diff_helpers::MapDiffItem::Added(e) => {
                let paths = comparison.entry_paths(&e.key, attr_type, defs);
                comparison.at_paths(&paths).rendered_change(
                    None,
                    Some(&e.value),
                    map_entry_subtype(attr_type, &e.key, defs),
                    defs,
                );
                entries.push(MapDiffEntryIR::Added {
                    key: RenderedKey::from_raw(&e.key),
                    value: render_value(&e.value),
                    annotation: None,
                });
            }
            crate::diff_helpers::MapDiffItem::Removed(e) => {
                let paths = comparison.entry_paths(&e.key, attr_type, defs);
                comparison.at_paths(&paths).rendered_change(
                    Some(&e.value),
                    None,
                    map_entry_subtype(attr_type, &e.key, defs),
                    defs,
                );
                entries.push(MapDiffEntryIR::Removed {
                    key: RenderedKey::from_raw(&e.key),
                    value: render_value(&e.value),
                });
            }
        }
    }

    entries
}

/// Build the per-attribute list-of-maps diff row, returning `None` when
/// every section of the diff is empty. The empty result occurs when the
/// only "difference" was an upstream-injected key that the IR builder
/// dropped (#2886) — semantically the attribute has no diff to show, so
/// the caller should treat it as effectively unchanged and let it roll
/// into the top-level `# (n unchanged attributes hidden)` summary.
fn build_list_of_maps_diff_row<R: ReferenceEquality>(
    key: &str,
    old_value: Option<&Value>,
    new_value: &Value,
    attr_type: Option<&AttributeType>,
    ctx: &AttributeDiffContext<'_, R>,
    forces_replacement: bool,
) -> Option<DetailRow> {
    let (unchanged, modified, added, removed) = compute_list_of_maps_diff_parts_with_explicit(
        old_value,
        new_value,
        attr_type,
        ctx.defs,
        ctx.detail,
        ctx.explicit_for_key(key),
        ctx.comparison,
    );
    let block = NonEmptyListOfMapsBlock::from_parts(unchanged, modified, added, removed)?;
    Some(list_of_maps_diff_row(
        key.to_string(),
        block,
        forces_replacement,
    ))
}

fn compute_list_of_maps_diff_parts<R: ReferenceEquality>(
    old_value: Option<&Value>,
    new_value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    comparison: ComparisonContext<'_, R>,
) -> (
    Vec<RenderedValue>,
    Vec<ListOfMapsDiffModified>,
    Vec<ListOfMapsDiffItem>,
    Vec<ListOfMapsDiffItem>,
) {
    compute_list_of_maps_diff_parts_with_explicit(
        old_value, new_value, attr_type, defs, detail, None, comparison,
    )
}

fn compute_list_of_maps_diff_parts_with_explicit<R: ReferenceEquality>(
    old_value: Option<&Value>,
    new_value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
    detail: DetailLevel,
    explicit: Option<&ProjectedAuthoring>,
    comparison: ComparisonContext<'_, R>,
) -> (
    Vec<RenderedValue>,
    Vec<ListOfMapsDiffModified>,
    Vec<ListOfMapsDiffItem>,
    Vec<ListOfMapsDiffItem>,
) {
    let new_items = match new_value {
        Value::Concrete(ConcreteValue::List(items)) => items,
        _ => return (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
    };
    let old_items = match old_value {
        Some(Value::Concrete(ConcreteValue::List(items))) => items,
        _ => &vec![] as &Vec<Value>,
    };

    // The element type for the list (e.g. the IAM policy `statement`
    // `Struct`); shared with differ/writeback list walks so Ref peeling
    // and already-at-element call sites cannot drift.
    let item_type = list_element_type(attr_type, defs);

    let (exact, mut old_matched) =
        crate::resource::match_equal_concrete_items(new_items, old_items);
    let mut new_matched = exact.iter().map(Option::is_some).collect::<Vec<_>>();

    // Phase 1: Find exact matches. Site 3 (carina#3073): schema-aware
    // so two statements differing only by enum spelling
    // (`effect: allow` vs `Allow`) match as identical instead of
    // being reported as removed+added.
    for (ni, new_item) in new_items.iter().enumerate() {
        if new_matched[ni] {
            continue;
        }
        for (oi, old_item) in old_items.iter().enumerate() {
            if !old_matched[oi]
                && schema_aware_equal(
                    old_item,
                    new_item,
                    item_type,
                    defs,
                    &comparison.at_paths(&comparison.index_paths(oi, ni)),
                )
            {
                old_matched[oi] = true;
                new_matched[ni] = true;
                break;
            }
        }
    }

    let unmatched_old: Vec<usize> = old_matched
        .iter()
        .enumerate()
        .filter(|(_, m)| !**m)
        .map(|(i, _)| i)
        .collect();
    let unmatched_new: Vec<usize> = new_matched
        .iter()
        .enumerate()
        .filter(|(_, m)| !**m)
        .map(|(i, _)| i)
        .collect();

    // Phase 2: pair unmatched items through the same schema-aware,
    // best-first routine used by differ and writeback.
    let mut paired: Vec<(usize, usize)> = Vec::new();
    let mut paired_old = vec![false; unmatched_old.len()];
    let mut paired_new = vec![false; unmatched_new.len()];

    let unmatched_new_items: Vec<&Value> = unmatched_new
        .iter()
        .map(|&index| &new_items[index])
        .collect();
    let unmatched_old_items: Vec<&Value> = unmatched_old
        .iter()
        .map(|&index| &old_items[index])
        .collect();
    for (ui_new, ui_old) in pair_list_elements(
        &unmatched_new_items,
        &unmatched_old_items,
        item_type,
        defs,
        &comparison
            .swapped()
            .with_indices(&[unmatched_new.clone(), unmatched_old.clone()]),
    )
    .into_iter()
    .enumerate()
    {
        if let Some(ui_old) = ui_old {
            paired.push((unmatched_old[ui_old], unmatched_new[ui_new]));
            paired_old[ui_old] = true;
            paired_new[ui_new] = true;
        }
    }

    let added_indices: Vec<usize> = unmatched_new
        .iter()
        .enumerate()
        .filter(|(i, _)| !paired_new[*i])
        .map(|(_, &ni)| ni)
        .collect();
    let removed_indices: Vec<usize> = unmatched_old
        .iter()
        .enumerate()
        .filter(|(i, _)| !paired_old[*i])
        .map(|(_, &oi)| oi)
        .collect();

    // Build output parts
    let mut unchanged = Vec::new();
    for (ni, new_item) in new_items.iter().enumerate() {
        if matches!(new_item, Value::Concrete(ConcreteValue::Map(_))) && new_matched[ni] {
            unchanged.push(render_value(new_item));
        }
    }

    let mut modified = Vec::new();
    for &(oi, ni) in &paired {
        if let (
            Value::Concrete(ConcreteValue::Map(old_map)),
            Value::Concrete(ConcreteValue::Map(new_map)),
        ) = (&old_items[oi], &new_items[ni])
        {
            let paths = comparison.index_paths(oi, ni);
            let comparison = comparison.at_paths(&paths);
            let element_explicit = explicit_list_element(explicit, oi);
            let mut keys: Vec<_> = new_map.keys().collect();
            keys.sort();
            let mut fields: Vec<ListOfMapsDiffField> = Vec::new();
            let mut unchanged_count: usize = 0;
            for k in keys {
                let paths = comparison.entry_paths(k, item_type, defs);
                let comparison = comparison.at_paths(&paths);
                let field_explicit = explicit_child(element_explicit, k);
                // Site 4 (carina#3073): resolve the struct field's
                // type so an enum-equal field (`effect: allow` vs
                // `Allow`) is treated as unchanged instead of emitting
                // a phantom `~ effect` sub-row under a sibling-changed
                // statement.
                let field_type = map_entry_subtype(item_type, k, defs);
                let field_same = old_map
                    .get(k)
                    .map(|old| schema_aware_equal(old, &new_map[k], field_type, defs, &comparison))
                    .unwrap_or(false);
                if field_same {
                    // #2881: drop unchanged fields from the IR; renderers
                    // surface them as `# (n unchanged fields hidden)`,
                    // mirroring the top-level `HiddenUnchanged` row.
                    unchanged_count += 1;
                    continue;
                }
                let old_val = old_map.get(k);
                if matches!(old_val, Some(Value::Concrete(ConcreteValue::Map(_))))
                    && matches!(&new_map[k], Value::Concrete(ConcreteValue::Map(_)))
                {
                    let nested = compute_map_diff_entries_with_explicit(
                        old_val,
                        &new_map[k],
                        field_type,
                        defs,
                        detail,
                        field_explicit,
                        comparison,
                    );
                    // carina#3258: when every nested entry was
                    // suppressed (display-equal phantom or
                    // schema-aware leaf-skip), the parent header alone
                    // — `~ { condition: }` — is itself a phantom row.
                    // Fold the field into the hidden-unchanged count
                    // instead of pushing an empty `NestedMapChanged`.
                    // Mirrors the same guard at the sibling
                    // `NestedMapDiff` site in
                    // `compute_map_diff_entries` (#2910).
                    if nested.is_empty() {
                        unchanged_count += 1;
                        continue;
                    }
                    fields.push(ListOfMapsDiffField::NestedMapChanged {
                        key: RenderedKey::from_raw(k),
                        entries: nested,
                    });
                } else if is_whole_value(field_explicit) && is_list_of_maps(&new_map[k]) {
                    comparison.rendered_change(old_val, Some(&new_map[k]), field_type, defs);
                    fields.push(ListOfMapsDiffField::Changed {
                        key: RenderedKey::from_raw(k),
                        old: old_val
                            .map(render_value)
                            .unwrap_or_else(|| render_other("(none)")),
                        new: render_value(&new_map[k]),
                    });
                } else if let Some(diff) =
                    compute_string_list_change(old_val, &new_map[k], field_type, defs)
                {
                    diff.record_rows(old_val, &new_map[k], field_type, defs, &comparison);
                    fields.push(ListOfMapsDiffField::StringListChanged {
                        key: RenderedKey::from_raw(k),
                        unchanged: diff.unchanged,
                        added: diff.added,
                        removed: diff.removed,
                    });
                } else {
                    let old_v = old_val
                        .map(render_value)
                        .unwrap_or_else(|| render_other("(none)"));
                    let new_v = render_value(&new_map[k]);
                    // carina#3258: see the renderer-truth note in
                    // `build_update_rows` (including the secret
                    // bypass). Fold display-equal peers into the
                    // per-element hidden-unchanged count so the
                    // summary stays consistent with the rendered
                    // evidence.
                    if old_v.plain() == new_v.plain()
                        && old_val.is_none_or(|v| !crate::value::contains_secret(v))
                        && !crate::value::contains_secret(&new_map[k])
                    {
                        unchanged_count += 1;
                        continue;
                    }
                    comparison.rendered_change(old_val, Some(&new_map[k]), field_type, defs);
                    fields.push(ListOfMapsDiffField::Changed {
                        key: RenderedKey::from_raw(k),
                        old: old_v,
                        new: new_v,
                    });
                }
            }
            // #2886: a paired item whose every desired key matched
            // state (`fields` empty) is semantically unchanged. Drop
            // it from the modified list rather than synthesizing a
            // `~ {}` row that would mislead the reader. The driver of
            // this case is upstream provider drift — state carrying a
            // key not in desired forces Phase 1 to reject the pair on
            // length mismatch, but Phase 2 still pairs by similarity.
            let Some(fields) = NonEmptyVec::from_vec(fields) else {
                continue;
            };
            // Only surface the count in Full mode — Explicit / NamesOnly
            // never emit hidden-counts at the top level either.
            let hidden_unchanged_count = if detail == DetailLevel::Full {
                unchanged_count
            } else {
                0
            };
            modified.push(ListOfMapsDiffModified {
                fields,
                hidden_unchanged_count,
            });
        }
    }

    for &index in &added_indices {
        comparison
            .at_paths(&comparison.index_paths(index, index))
            .rendered_change(None, Some(&new_items[index]), item_type, defs);
    }
    for &index in &removed_indices {
        comparison
            .at_paths(&comparison.index_paths(index, index))
            .rendered_change(Some(&old_items[index]), None, item_type, defs);
    }
    let added = collect_added_removed_items(&added_indices, new_items);
    let removed = collect_added_removed_items(&removed_indices, old_items);

    (unchanged, modified, added, removed)
}

/// Format a `# (n unchanged <noun> hidden)` summary for use under both
/// the top-level `DetailRow::HiddenUnchanged` row (noun = "attribute")
/// and the per-element list-of-maps unchanged-fields summary
/// (noun = "field"). Pluralizes in English (singular / `<noun>s`).
/// Defined here so CLI and TUI renderers share one source of truth and
/// don't drift in punctuation or wording.
///
/// ```
/// use carina_core::detail_rows::hidden_unchanged_summary;
/// assert_eq!(
///     hidden_unchanged_summary(1, "attribute"),
///     "# (1 unchanged attribute hidden)"
/// );
/// assert_eq!(
///     hidden_unchanged_summary(3, "field"),
///     "# (3 unchanged fields hidden)"
/// );
/// ```
pub fn hidden_unchanged_summary(count: usize, noun_singular: &str) -> String {
    let noun = if count == 1 {
        noun_singular.to_string()
    } else {
        format!("{}s", noun_singular)
    };
    format!("# ({} unchanged {} hidden)", count, noun)
}

/// Build alphabetically-sorted `ListOfMapsDiffItem`s from a list of map
/// indices into `items`. Non-map entries at the listed indices are silently
/// skipped — only `Value::Concrete(ConcreteValue::Map)` items contribute fields. This is what the
/// renderer consumes for the added/removed slots of a list-of-maps diff.
fn collect_added_removed_items(indices: &[usize], items: &[Value]) -> Vec<ListOfMapsDiffItem> {
    indices
        .iter()
        .filter_map(|&i| {
            if let Value::Concrete(ConcreteValue::Map(map)) = &items[i] {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                let fields = entries
                    .into_iter()
                    .map(|(k, v)| (RenderedKey::from_raw(k), PrettyValue::new(v.clone())))
                    .collect();
                Some(ListOfMapsDiffItem { fields })
            } else {
                None
            }
        })
        .collect()
}

/// Check whether the diff at this attribute should render via the
/// per-key `MapDiff` walk. True when `new_value` is a `Value::Concrete(ConcreteValue::Map)` and
/// `old_value` is either absent (attribute being added — #2936) or
/// itself a `Value::Concrete(ConcreteValue::Map)`. A non-Map old value (type mismatch, e.g.
/// string → map) keeps the inline `prev → next` form so the prior
/// scalar stays visible.
fn should_render_as_map_diff(old_value: Option<&Value>, new_value: &Value) -> bool {
    matches!(new_value, Value::Concrete(ConcreteValue::Map(_)))
        && matches!(
            old_value,
            None | Some(Value::Concrete(ConcreteValue::Map(_)))
        )
}

/// Compute a string-list diff for a single attribute (#2943).
///
/// Returns `Some(diff)` when `new_value` is a string-list shape,
/// `old_value` is either absent or also a string-list shape, and the
/// diff has at least one added or removed element. Returns `None`
/// otherwise — the caller falls through to the inline `Changed` form
/// so a type mismatch (e.g. string → list) keeps the prior scalar
/// visible.
fn compute_string_list_change(
    old_value: Option<&Value>,
    new_value: &Value,
    attr_type: Option<&AttributeType>,
    defs: &std::collections::BTreeMap<String, AttributeType>,
) -> Option<StringListChange> {
    let enum_context = attr_type
        .and_then(|attr_type| string_list_inner_type(attr_type, defs))
        .and_then(AttributeType::enum_parts)
        .map(|(_, values, _, _, dsl_map)| EnumListDiffContext {
            valid_values: values.into_iter().flatten().map(String::as_str).collect(),
            dsl_map,
        });

    let new_list = project_string_list_diff_elements(new_value, enum_context.as_ref())?
        .into_iter()
        .enumerate()
        .collect::<Vec<_>>();
    let old_list = match old_value {
        Some(old_value) => project_string_list_diff_elements(old_value, enum_context.as_ref())?,
        None => Vec::new(),
    }
    .into_iter()
    .enumerate()
    .collect::<Vec<_>>();
    // carina#3075: when the element type is a `Enum`, the set-diff
    // must compare enum *values*, not raw spellings — otherwise a
    // DSL-alias element (`allow`) vs its API-canonical form (`Allow`) is
    // reported as a phantom `- allow / + Allow` pair alongside any genuine
    // add/remove. Canonicalize only typed enum values to the API spelling.
    // Ordinary strings remain literal comparison keys (including dotted
    // prefixes), while the enum-list equality rule still compares keys
    // case-insensitively.
    let enum_typed = enum_context.is_some();
    let diff = crate::diff_helpers::compute_string_list_diff_by(
        &old_list,
        &new_list,
        |(_, left), (_, right)| {
            if enum_typed {
                crate::resource::enum_values_equal(&left.comparison_key, &right.comparison_key)
            } else {
                left.comparison_key == right.comparison_key
            }
        },
        |(index, element)| (*index, element.display.clone()),
    );
    if diff.added.is_empty() && diff.removed.is_empty() {
        return None;
    }
    let (added_indices, added) = diff.added.into_iter().unzip();
    let (removed_indices, removed) = diff.removed.into_iter().unzip();
    Some(StringListChange {
        unchanged: diff.unchanged.into_iter().map(|(_, value)| value).collect(),
        added,
        removed,
        added_indices,
        removed_indices,
    })
}

struct StringListChange {
    unchanged: Vec<RenderedValue>,
    added: Vec<RenderedValue>,
    removed: Vec<RenderedValue>,
    added_indices: Vec<usize>,
    removed_indices: Vec<usize>,
}

impl StringListChange {
    fn record_rows<R: ReferenceEquality>(
        &self,
        old: Option<&Value>,
        new: &Value,
        ty: Option<&AttributeType>,
        defs: &std::collections::BTreeMap<String, AttributeType>,
        context: &ComparisonContext<'_, R>,
    ) {
        let element = list_element_type(ty, defs);
        if let Some(items) = crate::resource::comparison_list_items(new) {
            for &index in &self.added_indices {
                context
                    .at_paths(&context.index_paths(index, index))
                    .rendered_change(None, Some(&items[index]), element, defs);
            }
        }
        if let Some(items) = old.and_then(crate::resource::comparison_list_items) {
            for &index in &self.removed_indices {
                context
                    .at_paths(&context.index_paths(index, index))
                    .rendered_change(Some(&items[index]), None, element, defs);
            }
        }
    }
}

struct StringListDiffElement {
    comparison_key: String,
    display: RenderedValue,
}

struct EnumListDiffContext<'a> {
    valid_values: Vec<&'a str>,
    dsl_map: crate::schema::DslMap<'a>,
}

/// Project a list-like value exactly once, retaining both the comparison key
/// and the display text from the same source element. Only typed enum values
/// are canonicalized; strings stay strings even when the schema's element
/// type is an enum.
fn project_string_list_diff_elements(
    value: &Value,
    enum_context: Option<&EnumListDiffContext<'_>>,
) -> Option<Vec<StringListDiffElement>> {
    match value {
        Value::Concrete(ConcreteValue::StringList(items)) => Some(
            items
                .iter()
                .map(|item| {
                    let plaintext = item.expose_plaintext();
                    StringListDiffElement {
                        comparison_key: plaintext.to_string(),
                        display: render_string_text(plaintext),
                    }
                })
                .collect(),
        ),
        Value::Concrete(ConcreteValue::List(items)) => items
            .iter()
            .map(|item| match item {
                Value::Concrete(ConcreteValue::String(text)) => {
                    let plaintext = text.expose_plaintext();
                    Some(StringListDiffElement {
                        comparison_key: plaintext.to_string(),
                        display: render_string_text(plaintext),
                    })
                }
                Value::Concrete(ConcreteValue::EnumIdentifier(identifier)) => {
                    let comparison_key = enum_context.map_or_else(
                        || identifier.as_str().to_string(),
                        |context| {
                            identifier
                                .canonical_api_spelling(&context.valid_values, &context.dsl_map)
                        },
                    );
                    Some(StringListDiffElement {
                        display: render_enum_text(comparison_key.clone()),
                        comparison_key,
                    })
                }
                Value::Concrete(ConcreteValue::CanonicalEnum(value)) => {
                    let comparison_key = value.api_value().to_string();
                    Some(StringListDiffElement {
                        display: render_enum_text(comparison_key.clone()),
                        comparison_key,
                    })
                }
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// Return a `List`'s element type, descending recursively through the lazy,
/// definition-aware Union-member view. A visited-node set terminates cyclic
/// Union aliases without hiding a reachable sibling List arm.
fn string_list_inner_type<'a>(
    attr_type: &'a AttributeType,
    defs: &'a std::collections::BTreeMap<String, AttributeType>,
) -> Option<&'a AttributeType> {
    fn on_path<'a>(
        attr_type: &'a AttributeType,
        defs: &'a std::collections::BTreeMap<String, AttributeType>,
        visited: &mut std::collections::HashSet<*const AttributeType>,
    ) -> Option<&'a AttributeType> {
        let resolved = attr_type.resolve_refs_with_defs(defs).as_attr();
        let identity = std::ptr::from_ref(resolved);
        if !visited.insert(identity) {
            return None;
        }
        let result = match resolved.shape_ref_free().ok()? {
            crate::schema::Shape::UnloadedSchemaType(_) => None,
            crate::schema::Shape::List {
                element_type: inner,
                ..
            } => Some(inner),
            crate::schema::Shape::Union => crate::schema::union_members_with_defs(resolved, defs)?
                .iter()
                .flatten()
                .find_map(|member| on_path(member.as_attr(), defs, visited)),
            crate::schema::Shape::Reference { .. }
            | crate::schema::Shape::String { .. }
            | crate::schema::Shape::Int { .. }
            | crate::schema::Shape::Float { .. }
            | crate::schema::Shape::Bool
            | crate::schema::Shape::Duration
            | crate::schema::Shape::Enum { .. }
            | crate::schema::Shape::Map { .. }
            | crate::schema::Shape::Struct { .. } => None,
        };
        visited.remove(&identity);
        result
    }

    on_path(attr_type, defs, &mut std::collections::HashSet::new())
}

#[cfg(test)]
mod tests {
    use crate::schema::{
        PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, PatternStructField,
    };

    use super::*;
    use crate::effect::{ChangedCreateOnly, EffectGeneration};
    use crate::explicit::{ExplicitFieldsView, ExplicitFieldsViewNode};
    use crate::parser::ProviderConfig;
    use crate::plan::{ReplaceDisplayMetadata, SavedPlan, UnresolvedSavedPlan};
    use crate::resource::{
        ExpandedConcreteValue as ConcreteValue, ExpandedResource as Resource,
        ExpandedValue as Value, ResolvedResource, ResourceId, State,
    };

    #[allow(clippy::too_many_arguments)]
    fn build_replace_detail_rows_from_display<S, D, V: crate::resource::PlanValueKind>(
        plan: &Plan<S, V>,
        to: &crate::resource::Resource<S, V, crate::resource::AbsoluteBindingAddress, D>,
        replacement: ReplaceDisplayInfo<'_>,
        historical_display: &HistoricalDisplayAttributes,
        registry: Option<&SchemaRegistry>,
        detail: DetailLevel,
        explicit: Option<&ExplicitFieldsView>,
        comparisons: DetailComparisons<'_>,
    ) -> Vec<DetailRow> {
        let base_registry = registry.cloned().unwrap_or_default();
        let (registry, provider) =
            crate::provider::comparison_fixture_for_test(&base_registry, std::iter::once(&to.id));
        super::build_replace_detail_rows_from_display(
            plan,
            to,
            replacement,
            historical_display,
            Some(&registry),
            detail,
            explicit,
            &provider,
            comparisons,
        )
        .expect("test replacement display must resolve its comparison")
    }

    fn compute_map_diff_entries(
        old_value: Option<&Value>,
        new_value: &Value,
        attr_type: Option<&AttributeType>,
        defs: &std::collections::BTreeMap<String, AttributeType>,
        detail: DetailLevel,
    ) -> Vec<MapDiffEntryIR> {
        let old_value = old_value.map(Value::to_snapshot);
        let new_value = new_value.to_snapshot();
        crate::differ::exact_comparison_schema_for_tests()
            .with_references(
                &crate::references::prepare_empty_for_tests(),
                &ResourceId::with_identity("test.Resource", "example"),
                |comparison| {
                    super::compute_map_diff_entries(
                        old_value.as_ref(),
                        &new_value,
                        attr_type,
                        defs,
                        detail,
                        *comparison,
                    )
                },
            )
            .unwrap()
    }

    fn compute_list_of_maps_diff_parts(
        old_value: Option<&Value>,
        new_value: &Value,
        attr_type: Option<&AttributeType>,
        defs: &std::collections::BTreeMap<String, AttributeType>,
        detail: DetailLevel,
    ) -> (
        Vec<RenderedValue>,
        Vec<ListOfMapsDiffModified>,
        Vec<ListOfMapsDiffItem>,
        Vec<ListOfMapsDiffItem>,
    ) {
        let old_value = old_value.map(Value::to_snapshot);
        let new_value = new_value.to_snapshot();
        crate::differ::exact_comparison_schema_for_tests()
            .with_references(
                &crate::references::prepare_empty_for_tests(),
                &ResourceId::with_identity("test.Resource", "example"),
                |comparison| {
                    super::compute_list_of_maps_diff_parts(
                        old_value.as_ref(),
                        &new_value,
                        attr_type,
                        defs,
                        detail,
                        *comparison,
                    )
                },
            )
            .unwrap()
    }

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::new(resource.with_dependency_phase(()))
    }

    fn rendered_key(key: &str) -> RenderedKey {
        RenderedKey::from_raw(key)
    }

    fn pretty_value(value: Value) -> PrettyValue {
        PrettyValue::new(value)
    }

    fn build_detail_rows(
        effect: &Effect,
        registry: Option<&SchemaRegistry>,
        detail: DetailLevel,
        delete_attributes: Option<&HashMap<ResourceId, BTreeMap<String, Value>>>,
        prev_explicit: Option<&HashMap<ResourceId, crate::explicit::ExplicitFieldsView>>,
    ) -> Vec<DetailRow> {
        let mut plan = Plan::new();
        plan.add(effect.clone());
        let mut historical_attributes = HistoricalDisplayAttributes::for_test_plan(&plan);
        if let Effect::Update { from, .. } = effect
            && let Some(update) = historical_attributes.updates.get_mut(&from.id)
        {
            update.stored_attributes = Some(from.attributes.clone());
        }
        let empty_nested_write_only = NestedWriteOnlyRecord::new();
        if let Some(delete_attributes) = delete_attributes {
            for key in effect.deleted_resource_attribute_keys() {
                if let Some(attributes) = delete_attributes.get(key.id()) {
                    historical_attributes.set_delete_from_provider_and_persisted(
                        key,
                        &crate::test_support::snapshot_attributes(attributes.clone()),
                        None,
                        &empty_nested_write_only,
                    );
                }
            }
        }
        let base_registry = registry.cloned().unwrap_or_default();
        let (registry, provider) = crate::provider::comparison_fixture_for_test(
            &base_registry,
            std::iter::once(effect.resource_id()),
        );
        build_detail_rows_by_instance(
            effect,
            Some(&registry),
            detail,
            &historical_attributes,
            prev_explicit,
            &provider,
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        )
        .expect("test detail display must resolve its comparison")
    }

    #[test]
    fn newly_authored_tags_do_not_render_additions_when_current_matches() {
        let rows = newly_authored_tag_rows("carina-rs/infra");
        crate::assert_differ_eq!(
            (rows).as_slice(),
            ([DetailRow::HiddenUnchanged { count: 2 }]).as_slice()
        );
    }

    #[test]
    fn newly_authored_tags_render_only_real_value_drift() {
        let rows = newly_authored_tag_rows("carina-rs/other");
        let [
            DetailRow::MapDiff { key, entries },
            DetailRow::HiddenUnchanged { count: 1 },
        ] = rows.as_slice()
        else {
            panic!("only tags should change: {rows:#?}");
        };
        assert_eq!(key, "tags");
        crate::assert_differ_eq!(
            entries.as_slice(),
            [MapDiffEntryIR::Changed {
                key: rendered_key("Repository"),
                old: render_value(&Value::Concrete(ConcreteValue::String(
                    "carina-rs/other".into()
                ))),
                new: render_value(&Value::Concrete(ConcreteValue::String(
                    "carina-rs/infra".into()
                ))),
                annotation: None,
            },]
            .as_slice()
        );
    }

    fn newly_authored_tag_rows(repository: &str) -> Vec<DetailRow> {
        let text = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
        let tags = |repository: &str| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                ("ManagedBy".into(), text("carina")),
                ("Repository".into(), text(repository)),
            ])))
        };
        let to = Resource::with_provider("test", "test.HostedZone", "zone", None)
            .with_attribute("name", text("carina-rs.dev"))
            .with_attribute("tags", tags("carina-rs/infra"));
        let from = State::existing(
            to.id.clone(),
            HashMap::from([
                ("name".into(), text("carina-rs.dev")),
                ("tags".into(), tags(repository)),
            ]),
        );
        let explicit = HashMap::from([(
            to.id.clone(),
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([
                        ("name".into(), ExplicitFieldsViewNode::Leaf),
                        (
                            "hosted_zone_tags".into(),
                            ExplicitFieldsViewNode::ListElements { elements: vec![] },
                        ),
                    ]),
                },
            },
        )]);
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("zone"),
            from: Box::new(from.to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["tags".into()],
        };
        let schema = PatternResourceSchema::new("test.HostedZone")
            .attribute(
                PatternAttributeSchema::optional("name", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "tags",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .build(),
            )
            .validate()
            .unwrap();
        let mut registry = SchemaRegistry::new();
        registry.insert("test", schema);

        build_detail_rows(
            &effect,
            Some(&registry),
            DetailLevel::Full,
            None,
            Some(&explicit),
        )
    }

    #[test]
    fn nested_aligned_rules_do_not_render_provider_added_elements() {
        let rule = |port, description: Option<&str>| {
            let mut fields =
                IndexMap::from([("port".into(), Value::Concrete(ConcreteValue::Int(port)))]);
            if let Some(description) = description {
                fields.insert(
                    "description".into(),
                    Value::Concrete(ConcreteValue::String(description.into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let outer = |nested| {
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(IndexMap::from([
                    ("port".into(), Value::Concrete(ConcreteValue::Int(80))),
                    (
                        "nested".into(),
                        Value::Concrete(ConcreteValue::List(nested)),
                    ),
                ])),
            )]))
        };
        for description in [None, Some("web")] {
            let to = Resource::new("test.Listener", "listener")
                .with_attribute("rules", outer(vec![rule(8080, description)]));
            let from = State::existing(
                to.id.clone(),
                HashMap::from([(
                    "rules".into(),
                    outer(vec![rule(8080, description), rule(8443, None)]),
                )]),
            );
            let explicit = HashMap::from([(
                to.id.clone(),
                ExplicitFieldsView {
                    node: ExplicitFieldsViewNode::Struct {
                        children: HashMap::from([(
                            "rules".into(),
                            ExplicitFieldsViewNode::ListElements {
                                elements: vec![ExplicitFieldsViewNode::Struct {
                                    children: HashMap::from([
                                        ("port".into(), ExplicitFieldsViewNode::Leaf),
                                        (
                                            "nested".into(),
                                            ExplicitFieldsViewNode::ListElements {
                                                elements: vec![
                                                    ExplicitFieldsViewNode::Struct {
                                                        children: HashMap::from([(
                                                            "port".into(),
                                                            ExplicitFieldsViewNode::Leaf,
                                                        )]),
                                                    },
                                                    ExplicitFieldsViewNode::Unrecorded,
                                                ],
                                            },
                                        ),
                                    ]),
                                }],
                            },
                        )]),
                    },
                },
            )]);
            let effect = Effect::Update {
                identifier: crate::effect::fixture_applied_identifier("listener"),
                from: Box::new(from.to_snapshot()),
                to: resolved(to),
                changed_attributes: vec!["rules".into()],
            };

            let rows = build_detail_rows(&effect, None, DetailLevel::Full, None, Some(&explicit));
            crate::assert_differ_eq!(
                (rows).as_slice(),
                ([DetailRow::HiddenUnchanged { count: 1 }]).as_slice()
            );
        }
    }

    #[test]
    fn paired_rule_descriptions_render_only_authored_element_drift() {
        let rule = |port, description: Option<&str>| {
            let mut fields =
                IndexMap::from([("port".into(), Value::Concrete(ConcreteValue::Int(port)))]);
            if let Some(description) = description {
                fields.insert(
                    "description".into(),
                    Value::Concrete(ConcreteValue::String(description.into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        for description in ["x", "changed"] {
            let to = Resource::new("test.Listener", "listener").with_attribute(
                "rules",
                Value::Concrete(ConcreteValue::List(vec![
                    rule(80, None),
                    rule(443, Some("x")),
                ])),
            );
            let from = State::existing(
                to.id.clone(),
                HashMap::from([(
                    "rules".into(),
                    Value::Concrete(ConcreteValue::List(vec![
                        rule(80, Some("provider default")),
                        rule(443, Some(description)),
                    ])),
                )]),
            );
            let element = ExplicitFieldsViewNode::Struct {
                children: HashMap::from([("port".into(), ExplicitFieldsViewNode::Leaf)]),
            };
            let explicit = HashMap::from([(
                to.id.clone(),
                ExplicitFieldsView {
                    node: ExplicitFieldsViewNode::Struct {
                        children: HashMap::from([(
                            "rules".into(),
                            ExplicitFieldsViewNode::ListElements {
                                elements: vec![element.clone(), element],
                            },
                        )]),
                    },
                },
            )]);
            let effect = Effect::Update {
                identifier: crate::effect::fixture_applied_identifier("listener"),
                from: Box::new(from.to_snapshot()),
                to: resolved(to),
                changed_attributes: vec!["rules".into()],
            };
            let rows = build_detail_rows(&effect, None, DetailLevel::Full, None, Some(&explicit));
            if description == "x" {
                crate::assert_differ_eq!(
                    (rows).as_slice(),
                    ([DetailRow::HiddenUnchanged { count: 1 }]).as_slice()
                );
                continue;
            }
            let [DetailRow::ListOfMapsDiff { key, block }] = rows.as_slice() else {
                panic!("only the authored description should change: {rows:#?}")
            };
            assert_eq!(key, "rules");
            assert!(block.added().is_empty());
            assert!(block.removed().is_empty());
            assert_eq!(block.unchanged().len(), 1);
            let [modified] = block.modified() else {
                panic!("only port 443 should change: {rows:#?}")
            };
            let [ListOfMapsDiffField::Changed { key, old, new }] = modified.fields.as_slice()
            else {
                panic!("only description should change: {rows:#?}")
            };
            assert_eq!(key.raw(), "description");
            assert_eq!(
                old,
                &render_value(&Value::Concrete(ConcreteValue::String("changed".into())))
            );
            assert_eq!(
                new,
                &render_value(&Value::Concrete(ConcreteValue::String("x".into())))
            );
        }
    }

    #[test]
    fn round2_saved_plan_update_preserves_nested_explicit_aware_rows() {
        let text = |s: &str| Value::Concrete(ConcreteValue::String(s.into()));
        let map = |items: &[(&str, &str)]| {
            Value::Concrete(ConcreteValue::Map(
                items
                    .iter()
                    .map(|(k, v)| (k.to_string(), text(v)))
                    .collect(),
            ))
        };
        let schema = PatternResourceSchema::new("test.Widget")
            .attribute(
                PatternAttributeSchema::optional(
                    "tags",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .build(),
            )
            .attribute(
                PatternAttributeSchema::optional(
                    "config",
                    PatternAttributeType::struct_(
                        "Settings",
                        vec![
                            PatternStructField::optional("mode", PatternAttributeType::string())
                                .build(),
                            PatternStructField::optional(
                                "server_default",
                                PatternAttributeType::string(),
                            )
                            .build(),
                        ],
                    ),
                )
                .build(),
            )
            .validate()
            .unwrap();
        let mut registry = SchemaRegistry::new();
        registry.insert("test", schema);
        let to = Resource::with_provider("test", "test.Widget", "example", None)
            .with_attribute("tags", map(&[("env", "prod"), ("stable", "same")]))
            .with_attribute("config", map(&[("mode", "new")]));
        let from = State::existing(
            to.id.clone(),
            HashMap::from([
                ("tags".into(), map(&[("env", "dev"), ("stable", "same")])),
                (
                    "config".into(),
                    map(&[("mode", "old"), ("server_default", "hidden")]),
                ),
            ]),
        );
        let explicit = ExplicitFieldsView {
            node: ExplicitFieldsViewNode::Struct {
                children: HashMap::from([
                    (
                        "tags".into(),
                        ExplicitFieldsViewNode::Struct {
                            children: HashMap::from([
                                ("env".into(), ExplicitFieldsViewNode::Leaf),
                                ("stable".into(), ExplicitFieldsViewNode::Leaf),
                            ]),
                        },
                    ),
                    (
                        "config".into(),
                        ExplicitFieldsViewNode::Struct {
                            children: HashMap::from([(
                                "mode".into(),
                                ExplicitFieldsViewNode::Leaf,
                            )]),
                        },
                    ),
                ]),
            },
        };
        let explicit = HashMap::from([(to.id.clone(), explicit)]);
        let effect = Effect::Update {
            from: Box::new((from).to_snapshot()),
            identifier: crate::effect::fixture_applied_identifier("example"),
            to: resolved(to.clone()),
            changed_attributes: vec!["config".into(), "tags".into()],
        };
        let expected = build_detail_rows(
            &effect,
            Some(&registry),
            DetailLevel::Full,
            None,
            Some(&explicit),
        );
        assert!(
            expected
                .iter()
                .any(|row| matches!(row, DetailRow::MapDiff { .. }))
        );
        let mut plan = Plan::new();
        plan.add(effect);
        let wire = serde_json::to_vec(&SavedPlan::from(crate::test_support::snapshot_plan(&plan)))
            .unwrap();
        let saved: UnresolvedSavedPlan = serde_json::from_slice(&wire).unwrap();
        let saved = saved.resolve_with_schemas(&registry).unwrap();
        let mut historical = HistoricalDisplayAttributes::for_test_plan(&saved);
        let update = historical.updates.get_mut(&to.id).unwrap();
        update.stored_attributes = Some(update.attributes.clone());
        let (schemas, provider) = crate::provider::comparison_fixture_for_test(&registry, [&to.id]);
        let actual = build_detail_rows_by_instance(
            &saved.effects()[0],
            Some(&schemas),
            DetailLevel::Full,
            &historical,
            Some(&explicit),
            &provider,
            DetailComparisons::RecordedEffects,
        )
        .unwrap();
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        assert!(!format!("{actual:?}").contains("server_default"));
    }

    #[test]
    fn saved_plan_reference_update_uses_recorded_changed_attributes_without_witness() {
        let string = |s: &str| Value::Concrete(ConcreteValue::String(s.into()));
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "test",
            crate::schema::ResourceSchema::new("keys.Resource")
                .attribute(
                    crate::schema::AttributeSchema::optional(
                        "key",
                        PatternAttributeType::reference(
                            crate::schema::TypeIdentity::new(
                                Some("test"),
                                ["keys", "Key"],
                                "Reference",
                            ),
                            None,
                            None,
                        ),
                    )
                    .build(),
                )
                .attribute(
                    crate::schema::AttributeSchema::optional(
                        "name",
                        PatternAttributeType::string(),
                    )
                    .build(),
                )
                .validate()
                .unwrap(),
        );
        let to = Resource::with_provider("test", "keys.Resource", "example", None)
            .with_attribute("key", string("alias/new"))
            .with_attribute("name", string("new"));
        let from = State {
            id: to.id.clone(),
            identifier: Some("resource-123".into()),
            attributes: std::collections::BTreeMap::from([
                ("key".into(), string("canonical/old")),
                ("name".into(), string("old")),
            ]),
            exists: true,
            dependency_bindings: Default::default(),
            partial_read: None,
        };
        for changed in [vec!["name".to_string()], vec!["key".to_string()]] {
            let effect = Effect::Update {
                identifier: crate::provider::AppliedIdentifier::new("resource-123").unwrap(),
                from: Box::new((from.clone()).to_snapshot()),
                to: resolved(to.clone()),
                changed_attributes: changed.clone(),
            };
            let mut plan = Plan::new();
            plan.add(effect.clone());
            let wire =
                serde_json::to_vec(&SavedPlan::from(crate::test_support::snapshot_plan(&plan)))
                    .unwrap();
            let unresolved: UnresolvedSavedPlan = serde_json::from_slice(&wire).unwrap();
            let saved_plan = unresolved.resolve_with_schemas(&registry).unwrap();
            let historical = HistoricalDisplayAttributes::for_test_plan(&saved_plan);
            let (schemas, provider) =
                crate::provider::comparison_fixture_for_test(&registry, [&to.id]);
            let rows = build_detail_rows_by_instance(
                &saved_plan.effects()[0],
                Some(&schemas),
                DetailLevel::Explicit,
                &historical,
                None,
                &provider,
                DetailComparisons::RecordedEffects,
            )
            .unwrap();
            let rendered = format!("{rows:?}");
            assert_eq!(
                rendered.contains("alias/new"),
                changed.contains(&"key".to_string()),
                "{rows:?}"
            );
        }
    }

    #[test]
    fn saved_replacement_retains_cascade_hints_payload_and_authored_name() {
        let to = Resource::new("test.Widget", "example")
            .with_attribute(
                "key",
                Value::Concrete(ConcreteValue::String("alias/live".into())),
            )
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("example-new".into())),
            );
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(to.clone())));
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(to.id.clone()),
            identifier: crate::effect::fixture_applied_identifier("old-widget"),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.replace_display_mut().push(ReplaceDisplayMetadata {
            create_idx: 0,
            delete_idx: 1,
            create_before_destroy: true,
            changed_create_only: ChangedCreateOnly::try_from(vec!["key".to_string()]).unwrap(),
            cascade_ref_hints: vec![("key".into(), "(known after apply)".into())],
            previous_attributes: crate::test_support::snapshot_attributes(HashMap::from([(
                "key".into(),
                Value::Concrete(ConcreteValue::String("key/old".into())),
            )])),
        });
        let rows = build_replace_detail_rows_from_display(
            &plan,
            &to,
            plan.replace_display_info().next().unwrap(),
            &HistoricalDisplayAttributes::for_test_plan(&plan),
            None,
            DetailLevel::Full,
            None,
            DetailComparisons::RecordedEffects,
        );
        assert!(rows.iter().any(|row| matches!(row, DetailRow::ReplaceCascade { key, new, .. } if key == "key" && new.plain() == "(known after apply)")), "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| matches!(row, DetailRow::Changed { key, new, .. } if key == "name" && new.plain() == "'example-new'")),
            "{rows:?}"
        );
    }

    #[test]
    fn redacted_saved_plan_update_and_replace_render_before_rehydration() {
        let secret = |plaintext: &str| {
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(plaintext.into()),
                )),
            ))
        };
        let attributes = |plaintext: &str| {
            IndexMap::from([
                ("password".to_string(), secret(plaintext)),
                (
                    "credentials".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::from([
                        ("token".into(), secret(plaintext)),
                        (
                            "public".into(),
                            Value::Concrete(ConcreteValue::String("public-value".into())),
                        ),
                    ]))),
                ),
            ])
        };
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "",
            PatternResourceSchema::new("test.Widget")
                .attribute(
                    PatternAttributeSchema::optional("password", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "credentials",
                        PatternAttributeType::map(PatternAttributeType::string()),
                    )
                    .build(),
                )
                .validate()
                .unwrap(),
        );
        for replacement in [false, true] {
            let mut desired = Resource::new("test.Widget", "example");
            for (key, value) in attributes("new-private-token") {
                desired.set_attr(key, value);
            }
            let id = desired.id.clone();
            let to = ResolvedResource::resolve_raw_fixture(desired, &registry).unwrap();
            let previous =
                crate::test_support::snapshot_attributes(attributes("old-private-token"));
            let mut plan = Plan::new();
            if replacement {
                plan.add(Effect::Create(to));
                plan.add(Effect::Delete {
                    id: crate::resource::ResolvedResourceId::new(id.clone()),
                    identifier: crate::effect::fixture_applied_identifier("widget-id"),
                    generation: EffectGeneration::Current,
                    directives: Default::default(),
                    binding: None,
                    dependencies: Default::default(),
                    explicit_dependencies: Default::default(),
                    blocked_by_updates: Default::default(),
                });
                plan.replace_display_mut().push(ReplaceDisplayMetadata {
                    create_idx: 0,
                    delete_idx: 1,
                    create_before_destroy: false,
                    changed_create_only: ChangedCreateOnly::try_from(vec!["password".to_string()])
                        .unwrap(),
                    cascade_ref_hints: Vec::new(),
                    previous_attributes: previous,
                });
            } else {
                plan.add(Effect::Update {
                    from: Box::new(crate::resource::SnapshotState::existing(
                        id.clone(),
                        previous,
                    )),
                    identifier: crate::effect::fixture_applied_identifier("widget-id"),
                    to,
                    changed_attributes: vec!["password".into(), "credentials".into()],
                });
            }
            let saved = crate::value::redact_secrets_in_plan(&plan).unwrap();
            let wire = serde_json::to_string(&SavedPlan::from(saved)).unwrap();
            assert!(!wire.contains("old-private-token"));
            assert!(!wire.contains("new-private-token"));
            let unresolved: UnresolvedSavedPlan = serde_json::from_str(&wire).unwrap();
            let loaded = unresolved.resolve_with_schemas(&registry).unwrap();
            let historical = HistoricalDisplayAttributes::for_test_plan(&loaded);
            let (registry, provider) =
                crate::provider::comparison_fixture_for_test(&registry, std::iter::once(&id));
            let rows = if replacement {
                let Effect::Create(to) = &loaded.effects()[0] else {
                    panic!("replacement create");
                };
                super::build_replace_detail_rows_from_display(
                    &loaded,
                    to,
                    loaded.replace_display_info().next().unwrap(),
                    &historical,
                    Some(&registry),
                    DetailLevel::Full,
                    None,
                    &provider,
                    DetailComparisons::RecordedEffects,
                )
            } else {
                build_detail_rows_by_instance(
                    &loaded.effects()[0],
                    Some(&registry),
                    DetailLevel::Full,
                    &historical,
                    None,
                    &provider,
                    DetailComparisons::RecordedEffects,
                )
            }
            .expect("redacted saved-plan rows must render before rehydration");
            assert!(rows.iter().any(|row| matches!(
                row,
                DetailRow::Changed { key, old, new }
                    | DetailRow::ChangedForcesReplacement { key, old, new }
                    if key == "password" && old.plain() == "(secret)" && new.plain() == "(secret)"
            )), "{rows:?}");
            let rendered = format!("{rows:?}");
            assert!(!rendered.contains("old-private-token"));
            assert!(!rendered.contains("new-private-token"));
            let masked = if replacement {
                &historical.deletes.values().next().unwrap().attributes
            } else {
                &historical.updates[&id].attributes
            };
            assert!(masked["password"].secret_hash().is_some());
            assert!(
                masked["credentials"]
                    .get("token")
                    .unwrap()
                    .secret_hash()
                    .is_some()
            );
        }
    }

    #[test]
    fn saved_plan_secret_rehydration_renders_from_rehydrated_effect() {
        let secret = |plaintext: &str| {
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String(plaintext.into()),
                )),
            ))
        };
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "",
            PatternResourceSchema::new("test.Widget")
                .attribute(
                    PatternAttributeSchema::optional("password", PatternAttributeType::string())
                        .build(),
                )
                .validate()
                .expect("secret fixture schema must be valid"),
        );
        let desired = Resource::new("test.Widget", "example")
            .with_attribute("password", secret("new-secret"));
        let id = desired.id.clone();
        let to = ResolvedResource::resolve_raw_fixture(desired.clone(), &registry)
            .expect("desired fixture resolves with its schema");
        let from = State::existing(
            id.clone(),
            HashMap::from([(
                "password".to_string(),
                Value::Concrete(ConcreteValue::String("old-secret".into())),
            )]),
        );
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            from: Box::new((from).to_snapshot()),
            identifier: crate::effect::fixture_applied_identifier("widget-id"),
            to,
            changed_attributes: vec!["password".to_string()],
        });

        let redacted =
            crate::value::redact_secrets_in_plan(&plan).expect("saved-plan fixture secrets redact");
        let wire =
            serde_json::to_string(&SavedPlan::from(redacted)).expect("saved plan serializes");
        let unresolved: UnresolvedSavedPlan =
            serde_json::from_str(&wire).expect("saved plan wire format deserializes");
        let loaded = unresolved
            .resolve_with_schemas(&registry)
            .expect("saved plan resolves with current schemas");

        let deferred_templates: crate::parser::ResolvedDeferredForExpressions =
            crate::parser::ResolvedDeferredForExpressions::from_expressions_for_test([]);
        let rehydrated = crate::value::rehydrate_plan_desired_secrets(
            &loaded,
            &HashMap::from([(id.clone(), desired)]),
            &HashMap::new(),
            &HashMap::new(),
            &deferred_templates,
        )
        .expect("fresh desired secret rehydrates the saved plan");
        let Effect::Update { to, .. } = &rehydrated.effects()[0] else {
            panic!("fixture must remain an Update effect");
        };
        assert!(matches!(
            to.attributes.get("password"),
            Some(crate::resource::Value::Deferred(
                crate::resource::DeferredValue::Secret(_)
            ))
        ));

        let historical = HistoricalDisplayAttributes::for_test_plan(&rehydrated);
        let (registry, provider) =
            crate::provider::comparison_fixture_for_test(&registry, std::iter::once(&id));
        let rows = build_detail_rows_by_instance(
            &rehydrated.effects()[0],
            Some(&registry),
            DetailLevel::Explicit,
            &historical,
            None,
            &provider,
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        )
        .expect("rehydrated update rows render");
        assert!(rows.iter().any(|row| matches!(
            row,
            DetailRow::Changed { key, .. } if key == "password"
        )));
    }

    fn replace_rows_for_test(
        from: State,
        to: Resource,
        changed_create_only: &[&str],
        detail: DetailLevel,
        cascade_ref_hints: Vec<(String, String)>,
        prev_explicit: Option<&HashMap<ResourceId, crate::explicit::ExplicitFieldsView>>,
    ) -> Vec<DetailRow> {
        let id = to.id.clone();
        let changed_create_only: Vec<String> = changed_create_only
            .iter()
            .map(|attr| (*attr).to_string())
            .collect();
        let comparison_attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(to.resolved_attributes()),
        );
        crate::differ::exact_comparison_schema_for_tests()
            .with_references(
                &crate::references::prepare_empty_for_tests(),
                &id,
                |comparison| {
                    build_replace_rows_from_attributes(
                        &crate::test_support::snapshot_attributes((from.attributes).clone()),
                        &CanonicalComparisonAttributes::from_unschematized(
                            crate::resource::UnschematizedComparisonAttributes::new(
                                from.attributes.clone(),
                            ),
                        ),
                        Some(&crate::test_support::snapshot_attributes(
                            (from.attributes).clone(),
                        )),
                        &NestedWriteOnlyRecord::new(),
                        &to,
                        &comparison_attributes,
                        &changed_create_only,
                        &cascade_ref_hints,
                        None,
                        detail,
                        prev_explicit.and_then(|map| map.get(&id)),
                        *comparison,
                    )
                },
            )
            .unwrap()
    }

    fn empty_struct_comparison_registry() -> SchemaRegistry {
        let config = PatternAttributeType::struct_(
            "Config",
            vec![PatternStructField::optional("label", PatternAttributeType::string()).build()],
        );
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "",
            PatternResourceSchema::new("test.Widget")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(PatternAttributeSchema::optional("config", config.clone()).build())
                .attribute(
                    PatternAttributeSchema::optional(
                        "settings",
                        PatternAttributeType::struct_(
                            "Settings",
                            vec![
                                PatternStructField::optional("x", PatternAttributeType::int())
                                    .build(),
                                PatternStructField::optional("config", config).build(),
                            ],
                        ),
                    )
                    .build(),
                )
                .validate()
                .expect("schema fixture must be valid"),
        );
        registry
    }

    #[test]
    fn update_rows_do_not_render_top_level_absent_equivalent_struct() {
        let id = ResourceId::with_identity("test.Widget", "example");
        let from = State::existing(
            id,
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("before".into())),
            )]),
        );
        let to = Resource::new("test.Widget", "example")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            )
            .with_attribute(
                "config",
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("widget-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["name".to_string()],
        };

        let rows = build_detail_rows(
            &effect,
            Some(&empty_struct_comparison_registry()),
            DetailLevel::Full,
            None,
            None,
        );

        assert!(matches!(
            rows.as_slice(),
            [DetailRow::Changed { key, .. }] if key == "name"
        ));
    }

    #[test]
    fn update_rows_do_not_render_nested_absent_equivalent_struct() {
        let settings = |include_config| {
            let mut fields =
                IndexMap::from([("x".to_string(), Value::Concrete(ConcreteValue::Int(1)))]);
            if include_config {
                fields.insert(
                    "config".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::new())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let id = ResourceId::with_identity("test.Widget", "example");
        let from = State::existing(
            id,
            HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                ),
                ("settings".to_string(), settings(false)),
            ]),
        );
        let to = Resource::new("test.Widget", "example")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            )
            .with_attribute("settings", settings(true));
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("widget-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["name".to_string()],
        };

        let rows = build_detail_rows(
            &effect,
            Some(&empty_struct_comparison_registry()),
            DetailLevel::Full,
            None,
            None,
        );

        assert!(matches!(
            rows.as_slice(),
            [
                DetailRow::Changed { key, .. },
                DetailRow::HiddenUnchanged { count: 1 }
            ] if key == "name"
        ));
    }

    #[test]
    fn update_rows_recanonicalize_parent_after_masking_ignored_missing_leaf() {
        let settings = |label: Option<&str>| {
            let mut fields =
                IndexMap::from([("x".to_string(), Value::Concrete(ConcreteValue::Int(1)))]);
            if let Some(label) = label {
                fields.insert(
                    "config".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                        "label".to_string(),
                        Value::Concrete(ConcreteValue::String(label.into())),
                    )]))),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let registry = empty_struct_comparison_registry();
        let id = ResourceId::with_identity("test.Widget", "example");
        let from = State::existing(
            id,
            HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                ),
                ("settings".to_string(), settings(None)),
            ]),
        );
        let mut to = Resource::new("test.Widget", "example")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            )
            .with_attribute("settings", settings(Some("configured")));
        to.directives.ignore_changes = vec![crate::resource::ParsedIgnorePath::new(vec![
            crate::resource::ParsedIgnorePathSegment::Attribute("settings".to_string()),
            crate::resource::ParsedIgnorePathSegment::Attribute("config".to_string()),
            crate::resource::ParsedIgnorePathSegment::Attribute("label".to_string()),
        ])];
        let to = ResolvedResource::resolve_raw_fixture(to, &registry)
            .expect("ignore_changes path must resolve");
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("widget-id"),
            from: Box::new((from).to_snapshot()),
            to,
            changed_attributes: vec!["name".to_string()],
        };

        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Explicit, None, None);

        assert!(matches!(
            rows.as_slice(),
            [DetailRow::Changed { key, .. }] if key == "name"
        ));
    }

    #[test]
    fn update_rows_canonicalize_persisted_list_elements_before_projection() {
        let rule = |include_empty_options| {
            let mut fields =
                IndexMap::from([("port".to_string(), Value::Concrete(ConcreteValue::Int(80)))]);
            if include_empty_options {
                fields.insert(
                    "opts".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::new())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let rules = |include_empty_options| {
            Value::Concrete(ConcreteValue::List(vec![rule(include_empty_options)]))
        };
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "",
            PatternResourceSchema::new("test.Widget")
                .attribute(
                    PatternAttributeSchema::optional("name", PatternAttributeType::string())
                        .build(),
                )
                .attribute(
                    PatternAttributeSchema::optional(
                        "rules",
                        PatternAttributeType::list(PatternAttributeType::struct_(
                            "Rule",
                            vec![
                                PatternStructField::required("port", PatternAttributeType::int())
                                    .build(),
                                PatternStructField::optional(
                                    "opts",
                                    PatternAttributeType::struct_(
                                        "Options",
                                        vec![
                                            PatternStructField::optional(
                                                "label",
                                                PatternAttributeType::string(),
                                            )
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
                .validate()
                .expect("schema fixture must be valid"),
        );
        let id = ResourceId::with_identity("test.Widget", "example");
        let from = State::existing(
            id.clone(),
            HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                ),
                ("rules".to_string(), rules(false)),
            ]),
        );
        let to = Resource::new("test.Widget", "example")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            )
            .with_attribute("rules", rules(true));
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("widget-id"),
            from: Box::new((from.clone()).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["name".to_string()],
        };
        let mut plan = Plan::new();
        plan.add(effect);
        let mut historical = HistoricalDisplayAttributes::for_test_plan(&plan);
        let persisted = PersistedAttributes::from_typed_persisted_wire_values(
            crate::test_support::snapshot_attributes(HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("before".into())),
                ),
                ("rules".to_string(), rules(true)),
            ])),
        )
        .expect("persisted attributes must encode");
        historical.set_update_from_provider_and_persisted(
            id.clone(),
            &crate::test_support::snapshot_attributes((from.attributes).clone()),
            Some(&persisted),
        );
        let explicit = HashMap::from([(
            id,
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([
                        ("name".to_string(), ExplicitFieldsViewNode::Leaf),
                        (
                            "rules".to_string(),
                            ExplicitFieldsViewNode::ListElements {
                                elements: vec![ExplicitFieldsViewNode::Struct {
                                    children: HashMap::from([
                                        ("port".to_string(), ExplicitFieldsViewNode::Leaf),
                                        (
                                            "opts".to_string(),
                                            ExplicitFieldsViewNode::Struct {
                                                children: HashMap::new(),
                                            },
                                        ),
                                    ]),
                                }],
                            },
                        ),
                    ]),
                },
            },
        )]);
        let (registry, provider) = crate::provider::comparison_fixture_for_test(
            &registry,
            std::iter::once(plan.effects()[0].resource_id()),
        );

        let rows = build_detail_rows_by_instance(
            &plan.effects()[0],
            Some(&registry),
            DetailLevel::Explicit,
            &historical,
            Some(&explicit),
            &provider,
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        )
        .expect("detail display must resolve its comparison");

        assert!(matches!(
            rows.as_slice(),
            [DetailRow::Changed { key, .. }] if key == "name"
        ));
    }

    #[test]
    fn update_rows_render_authored_empty_struct_as_provider_payload() {
        let id = ResourceId::with_identity("test.Widget", "example");
        let from = State::existing(
            id,
            HashMap::from([(
                "config".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "label".to_string(),
                    Value::Concrete(ConcreteValue::String("x".into())),
                )]))),
            )]),
        );
        let empty_config = Value::Concrete(ConcreteValue::Map(IndexMap::new()));
        let to =
            Resource::new("test.Widget", "example").with_attribute("config", empty_config.clone());
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("widget-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["config".to_string()],
        };

        let rows = build_detail_rows(
            &effect,
            Some(&empty_struct_comparison_registry()),
            DetailLevel::Full,
            None,
            None,
        );

        assert!(matches!(
            rows.as_slice(),
            [DetailRow::Changed { key, new, .. }]
                if key == "config" && new == &render_value(&empty_config)
        ));
    }

    fn resource_with_merged_default_tags(
        explicit_tags: IndexMap<String, Value>,
        default_tags: IndexMap<String, Value>,
    ) -> Resource {
        let mut resource = Resource::with_provider("test", "test.Widget", "widget", None)
            .with_attribute("tags", Value::Concrete(ConcreteValue::Map(explicit_tags)));
        let config = ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: (default_tags).try_into().unwrap(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "test",
            (PatternResourceSchema::new("test.Widget").attribute(
                PatternAttributeSchema::optional(
                    "tags",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        crate::provider::merge_default_tags(
            &config,
            std::slice::from_mut(&mut resource),
            &registry,
        )
        .expect("default tags must merge");
        resource
    }

    #[test]
    fn non_empty_list_of_maps_block_rejects_all_empty() {
        assert!(
            NonEmptyListOfMapsBlock::from_parts(Vec::new(), Vec::new(), Vec::new(), Vec::new())
                .is_none()
        );
    }

    #[test]
    fn non_empty_list_of_maps_block_accepts_any_non_empty_section() {
        let block = NonEmptyListOfMapsBlock::from_parts(
            vec![render_other("{ k: v }")],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .expect("non-empty unchanged section is valid");
        assert_eq!(block.unchanged().len(), 1);
        assert!(block.modified().is_empty());
    }

    #[test]
    fn test_names_only_returns_empty() {
        let resource = Resource::new("s3.Bucket", "my-bucket");
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::NamesOnly, None, None);
        assert!(rows.is_empty());
    }

    #[test]
    fn test_create_basic_attributes() {
        let resource = Resource::new("s3.Bucket", "my-bucket")
            .with_attribute(
                "bucket",
                Value::Concrete(ConcreteValue::String("my-bucket".into())),
            )
            .with_attribute(
                "region",
                Value::Concrete(ConcreteValue::String("us-east-1".into())),
            );
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], DetailRow::Attribute { key, .. } if key == "bucket"));
        assert!(matches!(&rows[1], DetailRow::Attribute { key, .. } if key == "region"));
    }

    #[test]
    fn create_tags_annotate_typed_default_tag_provenance() {
        let mut resource = Resource::with_provider("aws", "s3.Bucket", "my-bucket", None)
            .with_attribute(
                "tags",
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "Name".to_string(),
                    Value::Concrete(ConcreteValue::String("my-bucket".into())),
                )]))),
            );
        let config = ProviderConfig {
            name: "aws".to_string(),
            attributes: Default::default(),
            default_tags: (IndexMap::<String, _>::from([(
                "ManagedBy".to_string(),
                Value::Concrete(ConcreteValue::String("carina".into())),
            )]))
            .try_into()
            .unwrap(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let mut registry = SchemaRegistry::new();
        registry.insert(
            "aws",
            (PatternResourceSchema::new("s3.Bucket").attribute(
                PatternAttributeSchema::optional(
                    "tags",
                    PatternAttributeType::map(PatternAttributeType::string()),
                )
                .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        crate::provider::merge_default_tags(
            &config,
            std::slice::from_mut(&mut resource),
            &registry,
        )
        .expect("default tags must merge");
        let effect = Effect::Create(resolved(resource));

        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Explicit, None, None);

        let entries = rows
            .iter()
            .find_map(|row| match row {
                DetailRow::MapExpanded { key, entries } if key == "tags" => Some(entries),
                _ => None,
            })
            .expect("tags must render as an expanded map");
        assert!(entries.iter().any(|entry| {
            entry.key.raw() == "ManagedBy" && entry.annotation.as_deref() == Some("# default_tags")
        }));
        assert!(
            entries
                .iter()
                .any(|entry| { entry.key.raw() == "Name" && entry.annotation.is_none() })
        );
    }

    #[test]
    fn test_update_changed_attributes() {
        let from: State = State::existing(
            ResourceId::with_identity("s3.Bucket", "my-bucket"),
            [(
                "versioning".to_string(),
                Value::Concrete(ConcreteValue::String("Disabled".into())),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("s3.Bucket", "my-bucket").with_attribute(
            "versioning",
            Value::Concrete(ConcreteValue::String("Enabled".into())),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["versioning".to_string()],
        };
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert_eq!(rows.len(), 1);
        assert!(matches!(&rows[0], DetailRow::Changed { key, old, new }
            if key == "versioning"
                && old.plain() == "'Disabled'"
                && new.plain() == "'Enabled'"));
    }

    #[test]
    fn update_tags_annotate_only_desired_default_tag_entries() {
        let to = resource_with_merged_default_tags(
            IndexMap::from([(
                "UserWins".to_string(),
                Value::Concrete(ConcreteValue::String("user-new".into())),
            )]),
            IndexMap::from([
                (
                    "Added".to_string(),
                    Value::Concrete(ConcreteValue::String("added".into())),
                ),
                (
                    "Changed".to_string(),
                    Value::Concrete(ConcreteValue::String("default-new".into())),
                ),
                (
                    "UserWins".to_string(),
                    Value::Concrete(ConcreteValue::String("provider-default".into())),
                ),
            ]),
        );
        let from: State = State::existing(
            to.id.clone(),
            [(
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([
                    (
                        "Changed".to_string(),
                        Value::Concrete(ConcreteValue::String("default-old".into())),
                    ),
                    (
                        "Removed".to_string(),
                        Value::Concrete(ConcreteValue::String("removed".into())),
                    ),
                    (
                        "UserWins".to_string(),
                        Value::Concrete(ConcreteValue::String("user-old".into())),
                    ),
                ]))),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["tags".to_string()],
        };

        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        let entries = rows
            .iter()
            .find_map(|row| match row {
                DetailRow::MapDiff { key, entries } if key == "tags" => Some(entries.as_slice()),
                _ => None,
            })
            .expect("tags must render as a map diff");

        crate::assert_differ_eq!(
            entries,
            ([
                MapDiffEntryIR::Added {
                    key: rendered_key("Added"),
                    value: render_string_text("added"),
                    annotation: Some("# default_tags".to_string()),
                },
                MapDiffEntryIR::Changed {
                    key: rendered_key("Changed"),
                    old: render_string_text("default-old"),
                    new: render_string_text("default-new"),
                    annotation: Some("# default_tags".to_string()),
                },
                MapDiffEntryIR::Removed {
                    key: rendered_key("Removed"),
                    value: render_string_text("removed"),
                },
                MapDiffEntryIR::Changed {
                    key: rendered_key("UserWins"),
                    old: render_string_text("user-old"),
                    new: render_string_text("user-new"),
                    annotation: None,
                },
            ])
            .as_slice()
        );
    }

    #[test]
    fn update_tags_annotates_defaults_when_old_resource_has_no_tags() {
        let to = resource_with_merged_default_tags(
            IndexMap::new(),
            IndexMap::from([
                (
                    "ManagedBy".to_string(),
                    Value::Concrete(ConcreteValue::String("carina".into())),
                ),
                (
                    "Team".to_string(),
                    Value::Concrete(ConcreteValue::String("x".into())),
                ),
            ]),
        );
        let from = State::existing(to.id.clone(), HashMap::new());
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new(from),
            to: resolved(to),
            changed_attributes: vec!["tags".to_string()],
        };

        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        let entries = rows
            .iter()
            .find_map(|row| match row {
                DetailRow::MapDiff { key, entries } if key == "tags" => Some(entries.as_slice()),
                _ => None,
            })
            .expect("tags must render as a map diff");

        crate::assert_differ_eq!(
            entries,
            ([
                MapDiffEntryIR::Added {
                    key: rendered_key("ManagedBy"),
                    value: render_string_text("carina"),
                    annotation: Some("# default_tags".to_string()),
                },
                MapDiffEntryIR::Added {
                    key: rendered_key("Team"),
                    value: render_string_text("x"),
                    annotation: Some("# default_tags".to_string()),
                },
            ])
            .as_slice()
        );
    }

    #[test]
    fn replace_tags_annotate_only_desired_default_tag_entries() {
        let to = resource_with_merged_default_tags(
            IndexMap::from([(
                "UserWins".to_string(),
                Value::Concrete(ConcreteValue::String("user-new".into())),
            )]),
            IndexMap::from([
                (
                    "Added".to_string(),
                    Value::Concrete(ConcreteValue::String("added".into())),
                ),
                (
                    "Changed".to_string(),
                    Value::Concrete(ConcreteValue::String("default-new".into())),
                ),
                (
                    "UserWins".to_string(),
                    Value::Concrete(ConcreteValue::String("provider-default".into())),
                ),
            ]),
        )
        .with_attribute(
            "replacement_key",
            Value::Concrete(ConcreteValue::String("new".into())),
        );
        let previous_attributes = [
            (
                "replacement_key".to_string(),
                Value::Concrete(ConcreteValue::String("old".into())),
            ),
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([
                    (
                        "Changed".to_string(),
                        Value::Concrete(ConcreteValue::String("default-old".into())),
                    ),
                    (
                        "Removed".to_string(),
                        Value::Concrete(ConcreteValue::String("removed".into())),
                    ),
                    (
                        "UserWins".to_string(),
                        Value::Concrete(ConcreteValue::String("user-old".into())),
                    ),
                ]))),
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key, value.to_snapshot()))
        .collect();
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(to.clone())));
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(to.id.clone()),
            identifier: crate::effect::fixture_applied_identifier("old-widget"),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.replace_display_mut().push(ReplaceDisplayMetadata {
            create_idx: 0,
            delete_idx: 1,
            create_before_destroy: false,
            changed_create_only: ChangedCreateOnly::try_from(vec!["replacement_key".to_string()])
                .unwrap(),
            cascade_ref_hints: Vec::new(),
            previous_attributes,
        });

        // Saved-plan apply decodes this same Create resource and replacement
        // metadata. Round-trip here so the display path proves that desired
        // default-tag provenance survives serialization without being copied
        // into ReplaceDisplayMetadata.
        let plan =
            serde_json::from_str::<UnresolvedSavedPlan>(&serde_json::to_string(&plan).unwrap())
                .unwrap()
                .resolve_with_schemas(&SchemaRegistry::new())
                .unwrap();
        let Effect::Create(saved_to) = &plan.effects()[0] else {
            panic!("replacement create effect must survive saved-plan round trip");
        };
        let historical = HistoricalDisplayAttributes::for_test_plan(&plan);
        let rows = build_replace_detail_rows_from_display(
            &plan,
            saved_to,
            plan.replace_display_info().next().unwrap(),
            &historical,
            None,
            DetailLevel::Explicit,
            None,
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        );
        let entries = rows
            .iter()
            .find_map(|row| match row {
                DetailRow::MapDiff { key, entries } if key == "tags" => Some(entries.as_slice()),
                _ => None,
            })
            .expect("tags must render as a map diff during replacement");

        crate::assert_differ_eq!(
            entries,
            ([
                MapDiffEntryIR::Added {
                    key: rendered_key("Added"),
                    value: render_string_text("added"),
                    annotation: Some("# default_tags".to_string()),
                },
                MapDiffEntryIR::Changed {
                    key: rendered_key("Changed"),
                    old: render_string_text("default-old"),
                    new: render_string_text("default-new"),
                    annotation: Some("# default_tags".to_string()),
                },
                MapDiffEntryIR::Removed {
                    key: rendered_key("Removed"),
                    value: render_string_text("removed"),
                },
                MapDiffEntryIR::Changed {
                    key: rendered_key("UserWins"),
                    old: render_string_text("user-old"),
                    new: render_string_text("user-new"),
                    annotation: None,
                },
            ])
            .as_slice()
        );
    }

    #[test]
    fn test_update_hidden_unchanged_in_full_mode() {
        let from: State = State::existing(
            ResourceId::with_identity("s3.Bucket", "my-bucket"),
            [
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("test".into())),
                ),
                (
                    "region".to_string(),
                    Value::Concrete(ConcreteValue::String("us-east-1".into())),
                ),
                (
                    "versioning".to_string(),
                    Value::Concrete(ConcreteValue::String("Disabled".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("s3.Bucket", "my-bucket")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("test".into())),
            )
            .with_attribute(
                "region",
                Value::Concrete(ConcreteValue::String("us-east-1".into())),
            )
            .with_attribute(
                "versioning",
                Value::Concrete(ConcreteValue::String("Enabled".into())),
            );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["versioning".to_string()],
        };
        let rows = build_detail_rows(&effect, None, DetailLevel::Full, None, None);
        // 1 changed + 1 hidden unchanged (2 unchanged attrs)
        assert_eq!(rows.len(), 2);
        assert!(matches!(&rows[0], DetailRow::Changed { .. }));
        assert!(matches!(&rows[1], DetailRow::HiddenUnchanged { count: 2 }));
    }

    #[test]
    fn unchanged_count_excludes_server_only_field() {
        // awscc#206: server-only values exist in current, never in desired.
        let text = |value: &str| Value::Concrete(ConcreteValue::String(value.into()));
        let from = State::existing(
            ResourceId::with_identity("s3.Bucket", "my-bucket"),
            HashMap::from([
                ("authored".into(), text("a")),
                ("server_only".into(), text("s")),
                ("trigger_diff".into(), text("old-value")),
            ]),
        );
        let to = Resource::new("s3.Bucket", "my-bucket")
            .with_attribute("authored", text("a"))
            .with_attribute("trigger_diff", text("new-value"));
        let explicit = HashMap::from([(
            to.id.clone(),
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([("authored".into(), ExplicitFieldsViewNode::Leaf)]),
                },
            },
        )]);
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("my-bucket"),
            from: Box::new(from.to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["trigger_diff".into()],
        };

        for prior in [None, Some(&explicit)] {
            let rows = build_detail_rows(&effect, None, DetailLevel::Full, None, prior);
            let [
                DetailRow::Changed { key, .. },
                DetailRow::HiddenUnchanged { count: 1 },
            ] = rows.as_slice()
            else {
                panic!("server-only values must stay hidden: {rows:#?}");
            };
            assert_eq!(key, "trigger_diff");
        }
    }

    #[test]
    fn unchanged_count_includes_currently_authored_field() {
        // Both desired fields contribute even when prior authoring records only one.
        use crate::explicit::ExplicitFieldsView;

        let from: State = State::existing(
            ResourceId::with_identity("s3.Bucket", "my-bucket"),
            [
                (
                    "authored".to_string(),
                    Value::Concrete(ConcreteValue::String("a".into())),
                ),
                (
                    "newly_authored".to_string(),
                    Value::Concrete(ConcreteValue::String("s".into())),
                ),
                (
                    "trigger_diff".to_string(),
                    Value::Concrete(ConcreteValue::String("old-value".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("s3.Bucket", "my-bucket")
            .with_attribute(
                "authored",
                Value::Concrete(ConcreteValue::String("a".into())),
            )
            .with_attribute(
                "newly_authored",
                Value::Concrete(ConcreteValue::String("s".into())),
            )
            .with_attribute(
                "trigger_diff",
                Value::Concrete(ConcreteValue::String("new-value".into())),
            );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["trigger_diff".to_string()],
        };

        // Without prior evidence, both desired fields are unchanged.
        let rows_no_explicit = build_detail_rows(&effect, None, DetailLevel::Full, None, None);
        let no_explicit_count = rows_no_explicit.iter().find_map(|r| match r {
            DetailRow::HiddenUnchanged { count } => Some(*count),
            _ => None,
        });
        assert_eq!(
            no_explicit_count,
            Some(2),
            "both desired fields contribute to the unchanged count"
        );

        // Current desired authoring supplements the prior explicit tree.
        let mut explicit_map = HashMap::new();
        explicit_map.insert(
            ResourceId::with_identity("s3.Bucket", "my-bucket"),
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([
                        ("authored".to_string(), ExplicitFieldsViewNode::Leaf),
                        ("trigger_diff".to_string(), ExplicitFieldsViewNode::Leaf),
                    ]),
                },
            },
        );
        let rows = build_detail_rows(&effect, None, DetailLevel::Full, None, Some(&explicit_map));
        let projected_count = rows.iter().find_map(|r| match r {
            DetailRow::HiddenUnchanged { count } => Some(*count),
            _ => None,
        });
        assert_eq!(
            projected_count,
            Some(2),
            "current desired authoring must survive a missing prior child"
        );
    }

    #[test]
    fn test_delete_with_attributes() {
        let id = ResourceId::with_identity("s3.Bucket", "old-bucket");
        let effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(id.clone()),
            identifier: crate::effect::fixture_applied_identifier("old-bucket"),
            generation: crate::effect::EffectGeneration::Current,
            directives: crate::resource::Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut delete_attrs: HashMap<ResourceId, BTreeMap<String, Value>> = HashMap::new();
        delete_attrs.insert(
            id.clone(),
            [(
                "bucket".to_string(),
                Value::Concrete(ConcreteValue::String("old-bucket".into())),
            )]
            .into_iter()
            .collect(),
        );
        let rows = build_detail_rows(&effect, None, DetailLevel::Full, Some(&delete_attrs), None);
        assert_eq!(rows.len(), 1);
        assert!(matches!(&rows[0], DetailRow::Attribute { key, .. } if key == "bucket"));
    }

    #[test]
    fn delete_identifier_fallback_uses_the_typed_delete_identifier() {
        let id = ResourceId::with_identity("s3.Bucket", "old-bucket");
        let effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(id),
            identifier: crate::effect::fixture_applied_identifier("old-bucket"),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };

        let rows = build_detail_rows(&effect, None, DetailLevel::Full, None, None);
        assert!(
            rows.is_empty(),
            "the general builder must not add TUI-only rows"
        );

        let Some(DetailRow::Attribute { key, value, .. }) = delete_identifier_fallback_row(&effect)
        else {
            panic!("expected an identifier fallback row, got {rows:?}");
        };
        assert_eq!(key, "identifier");
        assert_eq!(value.plain(), "old-bucket");

        let create = Effect::Create(resolved(Resource::new("s3.Bucket", "new-bucket")));
        assert!(delete_identifier_fallback_row(&create).is_none());
    }

    #[test]
    fn test_update_removed_attribute() {
        let from: State = State::existing(
            ResourceId::with_identity("s3.Bucket", "my-bucket"),
            [
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("test".into())),
                ),
                (
                    "removed_attr".to_string(),
                    Value::Concrete(ConcreteValue::String("old-val".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("s3.Bucket", "my-bucket").with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("test".into())),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["removed_attr".to_string()],
        };
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert_eq!(rows.len(), 1);
        assert!(matches!(&rows[0], DetailRow::Removed { key, .. } if key == "removed_attr"));
    }

    #[test]
    fn replace_detail_rows_from_display_diff_previous_attributes_against_create() {
        let to = Resource::new("ec2.Vpc", "vpc").with_attribute(
            "cidr_block",
            Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
        );
        let previous_attributes = HashMap::from([(
            "cidr_block".to_string(),
            Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
        )]);
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(to.clone())));
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(to.id.clone()),
            identifier: crate::effect::fixture_applied_identifier("vpc-old"),
            generation: EffectGeneration::Current,
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.replace_display_mut().push(ReplaceDisplayMetadata {
            create_idx: 0,
            delete_idx: 1,
            create_before_destroy: false,
            changed_create_only: ChangedCreateOnly::try_from(vec!["cidr_block".to_string()])
                .unwrap(),
            cascade_ref_hints: Vec::new(),
            previous_attributes: crate::test_support::snapshot_attributes(previous_attributes),
        });
        let replacement = plan.replace_display_info().next().unwrap();
        let historical = HistoricalDisplayAttributes::for_test_plan(&plan);

        let rows = build_replace_detail_rows_from_display(
            &plan,
            &to,
            replacement,
            &historical,
            None,
            DetailLevel::Explicit,
            None,
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        );

        crate::assert_differ_eq!(
            rows,
            vec![DetailRow::ChangedForcesReplacement {
                key: "cidr_block".to_string(),
                old: render_string_text("10.0.0.0/16"),
                new: render_string_text("10.1.0.0/16"),
            }]
        );
    }

    #[test]
    fn persisted_delete_view_keeps_replacement_desired_secret_mask() {
        const PLAINTEXT: &str = "hunter2";
        let to = Resource::new("test.Widget", "widget").with_attribute(
            "comment",
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("rotated".into()),
                )),
            )),
        );
        let mut plan = Plan::new();
        plan.add(Effect::Create(resolved(to.clone())));
        plan.add(Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(to.id.clone()),
            identifier: crate::effect::fixture_applied_identifier("old-widget"),
            generation: EffectGeneration::Deposed(crate::resource::DeposedKey::new_unique()),
            directives: Default::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        });
        plan.replace_display_mut().push(ReplaceDisplayMetadata {
            create_idx: 0,
            delete_idx: 1,
            create_before_destroy: false,
            changed_create_only: ChangedCreateOnly::try_from(vec!["comment".to_string()]).unwrap(),
            cascade_ref_hints: Vec::new(),
            previous_attributes: crate::test_support::snapshot_attributes(HashMap::from([(
                "comment".to_string(),
                Value::Concrete(ConcreteValue::String(PLAINTEXT.into())),
            )])),
        });

        let Effect::Delete {
            id,
            identifier,
            generation,
            ..
        } = &plan.effects()[1]
        else {
            unreachable!()
        };
        let delete_key = DeletedInstanceKey::new(
            id.as_inner().clone(),
            generation.clone(),
            identifier.to_string(),
        );
        let persisted = PersistedAttributes::from_persisted_values(HashMap::from([(
            "comment".to_string(),
            crate::value::PersistedValue::encode_provider_value(
                &Value::Concrete(ConcreteValue::String(PLAINTEXT.into())),
                None,
            )
            .expect("encode persisted comment"),
        )]))
        .expect("persisted attributes");
        let deleted = HashMap::from([(
            delete_key.clone(),
            crate::resource::SnapshotState::existing(
                delete_key.id().clone(),
                persisted.to_values(),
            ),
        )]);
        let observations = crate::value::ObservationState::empty_for_test()
            .protect(crate::value::ObservationInputs::Display {
                plan: &plan,
                current: &HashMap::new(),
                deleted: &deleted,
            })
            .unwrap();
        let historical =
            HistoricalDisplayAttributes::from_observations(&plan, &observations).unwrap();

        let rows = build_replace_detail_rows_from_display(
            &plan,
            &to,
            plan.replace_display_info().next().unwrap(),
            &historical,
            None,
            DetailLevel::Explicit,
            None,
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        );
        let rendered = format!("{rows:?}");
        assert!(
            !rendered.contains(PLAINTEXT),
            "detail rows leaked: {rendered}"
        );
        assert!(
            rendered.contains("(secret)"),
            "secret was not masked: {rendered}"
        );
    }

    #[test]
    fn update_removed_list_of_maps_attribute_emits_list_diff_row() {
        let mut rule = IndexMap::new();
        rule.insert(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("legacy".into())),
        );
        rule.insert(
            "priority".to_string(),
            Value::Concrete(ConcreteValue::Int(10)),
        );
        let old_rules = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(rule.clone()),
        )]));
        let from: State = State::existing(
            ResourceId::with_identity("test.Widget", "beta"),
            [("rules".to_string(), old_rules)]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "beta");
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["rules".to_string()],
        };

        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);

        crate::assert_differ_eq!(
            rows,
            vec![DetailRow::ListOfMapsDiff {
                key: "rules".to_string(),
                block: NonEmptyListOfMapsBlock::from_parts(
                    vec![],
                    vec![],
                    vec![],
                    vec![ListOfMapsDiffItem {
                        fields: vec![
                            (
                                rendered_key("name"),
                                pretty_value(Value::Concrete(ConcreteValue::String(
                                    "legacy".into(),
                                ))),
                            ),
                            (
                                rendered_key("priority"),
                                pretty_value(Value::Concrete(ConcreteValue::Int(10)))
                            ),
                        ],
                    }],
                )
                .unwrap(),
            }]
        );
    }

    #[test]
    fn update_legacy_leaf_list_authoring_keeps_element_level_display() {
        let rule = |description: Option<&str>| {
            let mut fields =
                IndexMap::from([("port".to_string(), Value::Concrete(ConcreteValue::Int(80)))]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let id = ResourceId::with_identity("test.Listener", "listener");
        let from = State::existing(
            id.clone(),
            HashMap::from([(
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(vec![rule(Some("web")), rule(None)])),
            )]),
        );
        let to = Resource::new("test.Listener", "listener").with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![rule(None), rule(None)])),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("listener-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["rules".to_string()],
        };
        let explicit = HashMap::from([(
            id,
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([("rules".to_string(), ExplicitFieldsViewNode::Leaf)]),
                },
            },
        )]);

        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, Some(&explicit));

        assert!(
            rows.iter()
                .any(|row| matches!(row, DetailRow::ListOfMapsDiff { key, .. } if key == "rules")),
            "legacy Leaf must retain the ordinary element-level display: {rows:#?}"
        );
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row, DetailRow::Changed { key, .. } if key == "rules")),
            "legacy Leaf must not opt into whole-value display: {rows:#?}"
        );
    }

    #[test]
    fn update_whole_value_list_avoids_element_identity_display() {
        let rule = |description: Option<&str>| {
            let mut fields =
                IndexMap::from([("port".to_string(), Value::Concrete(ConcreteValue::Int(80)))]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let id = ResourceId::with_identity("test.Listener", "listener");
        let from = State::existing(
            id.clone(),
            HashMap::from([(
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(vec![rule(Some("web")), rule(None)])),
            )]),
        );
        let to = Resource::new("test.Listener", "listener").with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![rule(None), rule(None)])),
        );
        let authored = crate::explicit::build_from_resource(&to);
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("listener-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["rules".to_string()],
        };
        let pending = crate::explicit::PendingRemovals::try_new([vec![
            "rules".to_string(),
            "description".to_string(),
        ]])
        .unwrap();
        let explicit = HashMap::from([(id, ExplicitFieldsView::new(&authored, Some(&pending)))]);

        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, Some(&explicit));

        assert!(
            rows.iter()
                .any(|row| matches!(row, DetailRow::Changed { key, .. } if key == "rules")),
            "WholeList must render the list without element pairing: {rows:#?}"
        );
        assert!(format!("{rows:#?}").contains("description"));
    }

    #[test]
    fn update_nested_whole_value_list_avoids_element_identity_display() {
        let rule = |description: Option<&str>| {
            let mut fields =
                IndexMap::from([("port".to_string(), Value::Concrete(ConcreteValue::Int(80)))]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let settings = |rules| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(rules)),
            )])))
        };
        let id = ResourceId::with_identity("test.Listener", "listener");
        let from = State::existing(
            id.clone(),
            HashMap::from([(
                "settings".to_string(),
                settings(vec![rule(Some("web")), rule(None)]),
            )]),
        );
        let to = Resource::new("test.Listener", "listener")
            .with_attribute("settings", settings(vec![rule(None), rule(None)]));
        let authored = crate::explicit::build_from_resource(&to);
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("listener-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["settings".to_string()],
        };
        let pending = crate::explicit::PendingRemovals::try_new([vec![
            "settings".to_string(),
            "rules".to_string(),
            "description".to_string(),
        ]])
        .unwrap();
        let explicit = HashMap::from([(id, ExplicitFieldsView::new(&authored, Some(&pending)))]);

        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, Some(&explicit));

        let [DetailRow::MapDiff { key, entries }] = rows.as_slice() else {
            panic!("nested WholeList must stay inside the parent map row: {rows:#?}");
        };
        assert_eq!(key, "settings");
        assert!(matches!(
            entries.as_slice(),
            [MapDiffEntryIR::Changed { key, .. }] if key.raw() == "rules"
        ));
    }

    #[test]
    fn update_whole_value_nested_inside_list_element_avoids_inner_element_pairing() {
        let rule = |port: i64, description: Option<&str>, enabled: bool| {
            let mut fields = IndexMap::from([
                (
                    "port".to_string(),
                    Value::Concrete(ConcreteValue::Int(port)),
                ),
                (
                    "enabled".to_string(),
                    Value::Concrete(ConcreteValue::Bool(enabled)),
                ),
            ]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let listener = |rules| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("primary".into())),
                ),
                (
                    "settings".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                        "rules".to_string(),
                        Value::Concrete(ConcreteValue::List(rules)),
                    )]))),
                ),
            ])))
        };
        let id = ResourceId::with_identity("test.ListenerSet", "listeners");
        let from = State::existing(
            id.clone(),
            HashMap::from([(
                "listeners".to_string(),
                Value::Concrete(ConcreteValue::List(vec![listener(vec![
                    rule(80, Some("web"), true),
                    rule(443, None, true),
                ])])),
            )]),
        );
        let to = Resource::new("test.ListenerSet", "listeners").with_attribute(
            "listeners",
            Value::Concrete(ConcreteValue::List(vec![listener(vec![
                rule(80, None, false),
                rule(443, None, true),
            ])])),
        );
        let authored = crate::explicit::build_from_resource(&to);
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("listener-set-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["listeners".to_string()],
        };
        let pending = crate::explicit::PendingRemovals::try_new([vec![
            "listeners".to_string(),
            "settings".to_string(),
            "rules".to_string(),
            "description".to_string(),
        ]])
        .unwrap();
        let explicit = HashMap::from([(id, ExplicitFieldsView::new(&authored, Some(&pending)))]);

        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, Some(&explicit));

        let [DetailRow::ListOfMapsDiff { key, block }] = rows.as_slice() else {
            panic!("outer list must retain its element-level row: {rows:#?}");
        };
        assert_eq!(key, "listeners");
        let [modified] = block.modified() else {
            panic!("outer list must have one modified element: {block:#?}");
        };
        let Some(ListOfMapsDiffField::NestedMapChanged { key, entries }) = modified
            .fields
            .as_slice()
            .iter()
            .find(|field| matches!(field, ListOfMapsDiffField::NestedMapChanged { key, .. } if key.raw() == "settings"))
        else {
            panic!("settings must render as a nested map: {modified:#?}");
        };
        assert_eq!(key.raw(), "settings");
        assert!(matches!(
            entries.as_slice(),
            [MapDiffEntryIR::Changed { key, .. }] if key.raw() == "rules"
        ));
    }

    #[test]
    fn deleting_a_whole_list_element_keeps_aligned_element_display() {
        let rule = |port, description: Option<&str>| {
            let mut fields = IndexMap::from([(
                "port".to_string(),
                Value::Concrete(ConcreteValue::Int(port)),
            )]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let applied_rules = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, None),
        ]));
        let desired_rules = Value::Concrete(ConcreteValue::List(vec![rule(443, None)]));
        let applied: Resource = Resource::new("test.Listener", "listener")
            .with_attribute("rules", applied_rules.clone());
        let desired: Resource =
            Resource::new("test.Listener", "listener").with_attribute("rules", desired_rules);
        let stored =
            std::collections::BTreeMap::from([("rules".to_string(), applied_rules.clone())]);
        let sent = crate::executor::AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&applied),
        );
        let sent_desired = sent.sent_desired_attributes();
        let prior = crate::explicit::build_from_resource_for_stored_values_after_send(
            &applied,
            None,
            &stored,
            &sent_desired,
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        );
        let carried = crate::explicit::build_carried_from_resource_for_stored_values(
            &desired,
            &stored,
            &prior,
            &stored,
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        );
        let carried = carried.view();
        let ExplicitFieldsViewNode::Struct { children } = &carried.node else {
            panic!("expected carried root Struct");
        };
        assert!(matches!(
            children["rules"],
            ExplicitFieldsViewNode::ListElements { .. }
        ));

        let id = desired.id.clone();
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("listener-id"),
            from: Box::new(State::existing(
                id.clone(),
                crate::test_support::snapshot_attributes(stored),
            )),
            to: resolved(desired),
            changed_attributes: vec!["rules".to_string()],
        };
        let explicit = HashMap::from([(id, carried)]);
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, Some(&explicit));

        assert!(
            rows.iter()
                .any(|row| matches!(row, DetailRow::ListOfMapsDiff { key, .. } if key == "rules")),
            "whole-element deletion must retain element-level display: {rows:#?}"
        );
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row, DetailRow::Changed { key, .. } if key == "rules"))
        );
    }

    #[test]
    fn test_create_map_expanded() {
        let mut tags = IndexMap::new();
        tags.insert(
            "Name".to_string(),
            Value::Concrete(ConcreteValue::String("test".into())),
        );
        tags.insert(
            "Environment".to_string(),
            Value::Concrete(ConcreteValue::String("prod".into())),
        );
        let resource = Resource::new("s3.Bucket", "my-bucket")
            .with_attribute("tags", Value::Concrete(ConcreteValue::Map(tags)));
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            DetailRow::MapExpanded { key, entries } => {
                assert_eq!(key, "tags");
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0].key.plain(), "Environment");
                crate::assert_differ_eq!(
                    entries[0].value.value(),
                    &Value::Concrete(ConcreteValue::String("prod".into())).to_snapshot()
                );
                assert!(entries[0].annotation.is_none());
                assert_eq!(entries[1].key.plain(), "Name");
                crate::assert_differ_eq!(
                    entries[1].value.value(),
                    &Value::Concrete(ConcreteValue::String("test".into())).to_snapshot()
                );
                assert!(entries[1].annotation.is_none());
            }
            other => panic!("expected MapExpanded, got {:?}", other),
        }
    }

    /// Regression: a Map attribute whose entry value is itself a list-of-maps
    /// must retain its structure so the renderer can pretty-print it. If
    /// the build phase pre-stringifies entry values, the inline form
    /// `[{...}, {...}]` is locked in and the renderer cannot expand it
    /// onto multiple lines (issue #2409).
    #[test]
    fn test_create_map_expanded_carries_raw_value_for_nested_list_of_maps() {
        let mut statement1 = IndexMap::new();
        statement1.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("AllowRead".into())),
        );
        statement1.insert(
            "effect".to_string(),
            Value::Concrete(ConcreteValue::String("Allow".into())),
        );
        let mut statement2 = IndexMap::new();
        statement2.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("DenyWrite".into())),
        );
        statement2.insert(
            "effect".to_string(),
            Value::Concrete(ConcreteValue::String("Deny".into())),
        );
        let mut policy = IndexMap::new();
        policy.insert(
            "version".to_string(),
            Value::Concrete(ConcreteValue::String("2012-10-17".into())),
        );
        policy.insert(
            "statement".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::Map(statement1)),
                Value::Concrete(ConcreteValue::Map(statement2.clone())),
            ])),
        );
        let resource = Resource::new("iam.RolePolicy", "test").with_attribute(
            "policy_document",
            Value::Concrete(ConcreteValue::Map(policy)),
        );
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        let entries = rows
            .iter()
            .find_map(|r| match r {
                DetailRow::MapExpanded { key, entries } if key == "policy_document" => {
                    Some(entries)
                }
                _ => None,
            })
            .expect("expected MapExpanded row for policy_document");
        let stmt_entry = entries
            .iter()
            .find(|e| e.key.raw() == "statement")
            .expect("expected `statement` entry");
        match stmt_entry.value.value() {
            crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(items)) => {
                assert_eq!(items.len(), 2, "list-of-maps preserved structurally");
                assert!(
                    matches!(
                        items[0],
                        crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(_))
                    ),
                    "inner element kept as crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map), not stringified"
                );
            }
            other => panic!(
                "expected crate::resource::Value::Concrete(crate::resource::ConcreteValue::List), got {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_delete_map_expanded() {
        let id = ResourceId::with_identity("s3.Bucket", "old-bucket");
        let effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(id.clone()),
            identifier: crate::effect::fixture_applied_identifier("old-bucket"),
            generation: crate::effect::EffectGeneration::Current,
            directives: crate::resource::Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut tags = IndexMap::new();
        tags.insert(
            "Name".to_string(),
            Value::Concrete(ConcreteValue::String("test".into())),
        );
        let mut delete_attrs: HashMap<ResourceId, BTreeMap<String, Value>> = HashMap::new();
        delete_attrs.insert(
            id.clone(),
            [(
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(tags)),
            )]
            .into_iter()
            .collect(),
        );
        let rows = build_detail_rows(&effect, None, DetailLevel::Full, Some(&delete_attrs), None);
        assert_eq!(rows.len(), 1);
        match &rows[0] {
            DetailRow::MapExpanded { key, entries } => {
                assert_eq!(key, "tags");
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].key.plain(), "Name");
                crate::assert_differ_eq!(
                    entries[0].value.value(),
                    &Value::Concrete(ConcreteValue::String("test".into())).to_snapshot()
                );
            }
            other => panic!("expected MapExpanded, got {:?}", other),
        }
    }

    #[test]
    fn delete_row_list_of_maps_emits_pretty_attribute() {
        // Regression: the Delete path used to stringify list attributes onto
        // one long line (asymmetric with build_create_rows). A list-of-maps
        // like `domain_validation_options` must route through
        // PrettyAttribute so PrettyValue::render's vertical layout applies.
        let id = ResourceId::with_identity("acm.Certificate", "cert");
        let effect = Effect::Delete {
            id: crate::resource::ResolvedResourceId::new(id.clone()),
            identifier: crate::effect::fixture_applied_identifier("cert"),
            generation: crate::effect::EffectGeneration::Current,
            directives: crate::resource::Directives::default(),
            binding: None,
            dependencies: Default::default(),
            explicit_dependencies: Default::default(),
            blocked_by_updates: Default::default(),
        };
        let mut entry = IndexMap::new();
        entry.insert(
            "domain_name".to_string(),
            Value::Concrete(ConcreteValue::String("registry-dev.carina-rs.dev".into())),
        );
        entry.insert(
            "validation_method".to_string(),
            Value::Concrete(ConcreteValue::String("DNS".into())),
        );
        let dvo = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(entry),
        )]));
        let mut delete_attrs: HashMap<ResourceId, BTreeMap<String, Value>> = HashMap::new();
        delete_attrs.insert(
            id.clone(),
            [("domain_validation_options".to_string(), dvo)]
                .into_iter()
                .collect(),
        );

        let rows = build_detail_rows(&effect, None, DetailLevel::Full, Some(&delete_attrs), None);

        let pretty_value = rows.iter().find_map(|row| match row {
            DetailRow::PrettyAttribute { key, value } if key == "domain_validation_options" => {
                Some(value)
            }
            _ => None,
        });
        assert!(
            pretty_value.is_some(),
            "expected PrettyAttribute row for domain_validation_options, got: {rows:?}"
        );
        assert!(
            matches!(
                pretty_value.unwrap().value(),
                crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(_))
            ),
            "PrettyAttribute should retain the list structure behind its typed wrapper"
        );
    }

    #[test]
    fn test_replace_basic() {
        let from = State::existing(
            ResourceId::with_identity("ec2.Vpc", "my-vpc"),
            [(
                "cidr_block".to_string(),
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("ec2.Vpc", "my-vpc").with_attribute(
            "cidr_block",
            Value::Concrete(ConcreteValue::String("10.1.0.0/16".into())),
        );
        let rows = replace_rows_for_test(
            from,
            to,
            &["cidr_block"],
            DetailLevel::Explicit,
            vec![],
            None,
        );
        assert_eq!(rows.len(), 1);
        assert!(matches!(
            &rows[0],
            DetailRow::ChangedForcesReplacement { key, .. } if key == "cidr_block"
        ));
    }

    #[test]
    fn replace_removed_create_only_attribute_emits_detail_row() {
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "beta"),
            [(
                "legacy_token".to_string(),
                Value::Concrete(ConcreteValue::String("tok".into())),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "beta");
        let rows = replace_rows_for_test(
            from,
            to,
            &["legacy_token"],
            DetailLevel::Explicit,
            vec![],
            None,
        );

        crate::assert_differ_eq!(
            rows,
            vec![DetailRow::ReplaceRemoved {
                key: "legacy_token".to_string(),
                old: render_string_text("tok"),
            }]
        );
    }

    #[test]
    fn replace_removed_create_only_map_attribute_emits_map_diff_row() {
        let mut settings = IndexMap::new();
        settings.insert(
            "mode".to_string(),
            Value::Concrete(ConcreteValue::String("legacy".into())),
        );
        settings.insert(
            "version".to_string(),
            Value::Concrete(ConcreteValue::Int(1)),
        );
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "beta"),
            [(
                "settings".to_string(),
                Value::Concrete(ConcreteValue::Map(settings)),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "beta");
        let rows =
            replace_rows_for_test(from, to, &["settings"], DetailLevel::Explicit, vec![], None);

        crate::assert_differ_eq!(
            rows,
            vec![DetailRow::MapDiffForcesReplacement {
                key: "settings".to_string(),
                entries: NonEmptyVec::from_vec(vec![
                    MapDiffEntryIR::Removed {
                        key: rendered_key("mode"),
                        value: render_string_text("legacy"),
                    },
                    MapDiffEntryIR::Removed {
                        key: rendered_key("version"),
                        value: render_value(&Value::Concrete(ConcreteValue::Int(1))),
                    },
                ])
                .unwrap(),
            }]
        );
    }

    #[test]
    fn replace_removed_create_only_list_of_maps_attribute_emits_list_diff_row() {
        let mut rule = IndexMap::new();
        rule.insert(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("legacy".into())),
        );
        rule.insert(
            "priority".to_string(),
            Value::Concrete(ConcreteValue::Int(10)),
        );
        let old_rules = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(rule.clone()),
        )]));
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "beta"),
            [("rules".to_string(), old_rules)]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "beta");
        let rows = replace_rows_for_test(from, to, &["rules"], DetailLevel::Explicit, vec![], None);

        crate::assert_differ_eq!(
            rows,
            vec![DetailRow::ListOfMapsDiffForcesReplacement {
                key: "rules".to_string(),
                block: NonEmptyListOfMapsBlock::from_parts(
                    vec![],
                    vec![],
                    vec![],
                    vec![ListOfMapsDiffItem {
                        fields: vec![
                            (
                                rendered_key("name"),
                                pretty_value(Value::Concrete(ConcreteValue::String(
                                    "legacy".into(),
                                ))),
                            ),
                            (
                                rendered_key("priority"),
                                pretty_value(Value::Concrete(ConcreteValue::Int(10)))
                            ),
                        ],
                    }],
                )
                .unwrap(),
            }]
        );
    }

    #[test]
    fn replace_rows_include_non_forcing_attribute_diffs_and_count_only_equal_attributes() {
        let from = State::existing(
            ResourceId::with_identity("wafv2.WebAcl", "edge"),
            [
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("edge-old".into())),
                ),
                (
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String("old description".into())),
                ),
                (
                    "metric_name".to_string(),
                    Value::Concrete(ConcreteValue::String("edge-old-metric".into())),
                ),
                (
                    "rule_metric_name".to_string(),
                    Value::Concrete(ConcreteValue::String("rule-old".into())),
                ),
                (
                    "scope".to_string(),
                    Value::Concrete(ConcreteValue::String("CLOUDFRONT".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("wafv2.WebAcl", "edge")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("edge-new".into())),
            )
            .with_attribute(
                "description",
                Value::Concrete(ConcreteValue::String("new description".into())),
            )
            .with_attribute(
                "metric_name",
                Value::Concrete(ConcreteValue::String("edge-new-metric".into())),
            )
            .with_attribute(
                "rule_metric_name",
                Value::Concrete(ConcreteValue::String("rule-new".into())),
            )
            .with_attribute(
                "scope",
                Value::Concrete(ConcreteValue::String("CLOUDFRONT".into())),
            );
        let rows = replace_rows_for_test(from, to, &["name"], DetailLevel::Full, vec![], None);

        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::ChangedForcesReplacement { key, old, new }
                    if key == "name"
                        && old.plain() == "'edge-old'"
                        && new.plain() == "'edge-new'"
            )),
            "create-only name diff should still be marked as forcing replacement: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::Changed { key, old, new }
                    if key == "description"
                        && old.plain() == "'old description'"
                        && new.plain() == "'new description'"
            )),
            "non-forcing description diff must render as a normal diff row: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::Changed { key, old, new }
                    if key == "metric_name"
                        && old.plain() == "'edge-old-metric'"
                        && new.plain() == "'edge-new-metric'"
            )),
            "non-forcing metric_name diff must render as a normal diff row: {rows:?}"
        );
        assert_eq!(
            rows.iter().find_map(|row| match row {
                DetailRow::HiddenUnchanged { count } => Some(*count),
                _ => None,
            }),
            Some(1),
            "HiddenUnchanged must count only genuinely equal attributes: {rows:?}"
        );
    }

    #[test]
    fn replace_same_forcing_key_prefers_cascade_ref_hint() {
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "w"),
            [(
                "arn".to_string(),
                Value::Concrete(ConcreteValue::String("arn:old".into())),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "w").with_attribute(
            "arn",
            Value::Concrete(ConcreteValue::String("arn:old".into())),
        );
        let rows = replace_rows_for_test(
            from,
            to,
            &["arn"],
            DetailLevel::Explicit,
            vec![("arn".to_string(), "${web_acl.arn}".to_string())],
            None,
        );

        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::ReplaceCascade { key, old, new }
                    if key == "arn"
                        && old.plain() == "'arn:old'"
                        && new.plain() == "${web_acl.arn}"
            )),
            "same forcing key should render ReplaceCascade with the cascade hint: {rows:?}"
        );
    }

    #[test]
    fn replace_same_forcing_key_without_cascade_ref_hint_formats_new_value() {
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "w"),
            [(
                "arn".to_string(),
                Value::Concrete(ConcreteValue::String("arn:old".into())),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "w").with_attribute(
            "arn",
            Value::Concrete(ConcreteValue::String("arn:old".into())),
        );
        let rows = replace_rows_for_test(from, to, &["arn"], DetailLevel::Explicit, vec![], None);

        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::ReplaceCascade { key, old, new }
                    if key == "arn"
                        && old.plain() == "'arn:old'"
                        && new.plain() == "'arn:old'"
            )),
            "same forcing key should fall back to formatting the new value: {rows:?}"
        );
    }

    #[test]
    fn replace_forcing_list_of_maps_keeps_row_when_nested_diff_collapses() {
        let mut old_condition = IndexMap::new();
        old_condition.insert(
            "string_equals".to_string(),
            Value::Concrete(ConcreteValue::StringList(vec!["x".into()])),
        );
        let mut new_condition = IndexMap::new();
        new_condition.insert(
            "string_equals".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("x".into()),
            )])),
        );
        let mut old_item = IndexMap::new();
        old_item.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("shared".into())),
        );
        old_item.insert(
            "condition".to_string(),
            Value::Concrete(ConcreteValue::Map(old_condition)),
        );
        let mut new_item = IndexMap::new();
        new_item.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("shared".into())),
        );
        new_item.insert(
            "condition".to_string(),
            Value::Concrete(ConcreteValue::Map(new_condition)),
        );
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "w"),
            [(
                "rules".to_string(),
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::Map(old_item),
                )])),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "w").with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(new_item),
            )])),
        );
        let rows = replace_rows_for_test(from, to, &["rules"], DetailLevel::Full, vec![], None);

        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::ForceReplaceListOfMapsHeader { key } if key == "rules"
            )),
            "forcing list-of-maps key must render as a header-only row when nested diffs collapse: {rows:?}"
        );
    }

    #[test]
    fn replace_forcing_map_keeps_row_when_nested_diff_collapses() {
        let mut old_settings = IndexMap::new();
        old_settings.insert(
            "principal".to_string(),
            Value::Concrete(ConcreteValue::StringList(vec![
                "arn:aws:iam::123:oidc-provider/x".into(),
            ])),
        );
        let mut new_settings = IndexMap::new();
        new_settings.insert(
            "principal".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("arn:aws:iam::123:oidc-provider/x".into()),
            )])),
        );
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "w"),
            [(
                "settings".to_string(),
                Value::Concrete(ConcreteValue::Map(old_settings)),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "w").with_attribute(
            "settings",
            Value::Concrete(ConcreteValue::Map(new_settings)),
        );
        let rows = replace_rows_for_test(from, to, &["settings"], DetailLevel::Full, vec![], None);

        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::ForceReplaceMapHeader { key } if key == "settings"
            )),
            "forcing map key must render as a header-only row when nested diffs collapse: {rows:?}"
        );
    }

    #[test]
    fn replace_forcing_display_equal_scalar_still_renders_forcing_row() {
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "w"),
            [(
                "aliases".to_string(),
                Value::Concrete(ConcreteValue::StringList(vec!["only-one".into()])),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "w").with_attribute(
            "aliases",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("only-one".into()),
            )])),
        );
        let rows = replace_rows_for_test(from, to, &["aliases"], DetailLevel::Full, vec![], None);

        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::ChangedForcesReplacement { key, old, new }
                    if key == "aliases"
                        && old.plain() == "['only-one']"
                        && new.plain() == "['only-one']"
            )),
            "forcing display-equal scalar key must remain visible: {rows:?}"
        );
    }

    #[test]
    fn replace_forcing_key_uses_raw_old_value_when_explicit_projection_omits_it() {
        use crate::explicit::ExplicitFieldsView;

        let id = ResourceId::with_identity("test.Widget", "w");
        let from = State::existing(
            id.clone(),
            [
                (
                    "server_defaulted_name".to_string(),
                    Value::Concrete(ConcreteValue::String("old-name".into())),
                ),
                (
                    "authored".to_string(),
                    Value::Concrete(ConcreteValue::String("kept".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "w")
            .with_attribute(
                "server_defaulted_name",
                Value::Concrete(ConcreteValue::String("new-name".into())),
            )
            .with_attribute(
                "authored",
                Value::Concrete(ConcreteValue::String("kept".into())),
            );
        let explicit = HashMap::from([(
            id,
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([(
                        "authored".to_string(),
                        ExplicitFieldsViewNode::Leaf,
                    )]),
                },
            },
        )]);

        let rows = replace_rows_for_test(
            from,
            to,
            &["server_defaulted_name"],
            DetailLevel::Full,
            vec![],
            Some(&explicit),
        );

        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::ChangedForcesReplacement { key, old, new }
                    if key == "server_defaulted_name"
                        && old.plain() == "'old-name'"
                        && new.plain() == "'new-name'"
            )),
            "forcing key should use raw state old value even when projection omits it: {rows:?}"
        );
    }

    #[test]
    fn replace_forcing_list_prefers_projected_old_value_over_raw_server_elements() {
        let keyed = |key: &str, value: &str| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                (
                    "key".to_string(),
                    Value::Concrete(ConcreteValue::String(key.to_string().into())),
                ),
                (
                    "value".to_string(),
                    Value::Concrete(ConcreteValue::String(value.to_string().into())),
                ),
            ])))
        };
        let id = ResourceId::with_identity("test.Widget", "w");
        let from = State::existing(
            id.clone(),
            HashMap::from([(
                "attributes".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    keyed("authored", "old"),
                    keyed("server-default", "filled"),
                ])),
            )]),
        );
        let to = Resource::new("test.Widget", "w").with_attribute(
            "attributes",
            Value::Concrete(ConcreteValue::List(vec![keyed("authored", "new")])),
        );
        let authored_element = ExplicitFieldsViewNode::Struct {
            children: HashMap::from([
                ("key".to_string(), ExplicitFieldsViewNode::Leaf),
                ("value".to_string(), ExplicitFieldsViewNode::Leaf),
            ]),
        };
        let explicit = HashMap::from([(
            id,
            ExplicitFieldsView {
                node: ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([(
                        "attributes".to_string(),
                        ExplicitFieldsViewNode::ListElements {
                            elements: vec![authored_element, ExplicitFieldsViewNode::Unrecorded],
                        },
                    )]),
                },
            },
        )]);

        let rows = replace_rows_for_test(
            from,
            to,
            &["attributes"],
            DetailLevel::Full,
            vec![],
            Some(&explicit),
        );

        let [DetailRow::ListOfMapsDiffForcesReplacement { key, block }] = rows.as_slice() else {
            panic!("forcing list must render a list diff: {rows:#?}");
        };
        assert_eq!(key, "attributes");
        assert_eq!(block.modified().len(), 1);
        assert!(block.removed().is_empty());
        assert!(block.added().is_empty());
    }

    #[test]
    fn replace_rows_include_non_forcing_removed_attributes() {
        let from = State::existing(
            ResourceId::with_identity("test.Widget", "w"),
            [
                (
                    "external_name".to_string(),
                    Value::Concrete(ConcreteValue::String("old-name".into())),
                ),
                (
                    "tag".to_string(),
                    Value::Concrete(ConcreteValue::String("legacy".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("test.Widget", "w").with_attribute(
            "external_name",
            Value::Concrete(ConcreteValue::String("new-name".into())),
        );
        let rows = replace_rows_for_test(
            from,
            to,
            &["external_name"],
            DetailLevel::Explicit,
            vec![],
            None,
        );

        assert!(
            rows.iter()
                .any(|row| matches!(row, DetailRow::Removed { key, old }
                    if key == "tag" && old.plain() == "'legacy'")),
            "replace rows must render non-forcing removed attributes alongside forcing changes: {rows:?}"
        );
    }

    #[test]
    fn create_row_list_of_maps_emits_pretty_attribute() {
        let mut entry = indexmap::IndexMap::new();
        entry.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("S1".into())),
        );
        entry.insert(
            "effect".to_string(),
            Value::Concrete(ConcreteValue::String("Allow".into())),
        );
        let resource = Resource::new("iam.RolePolicy", "test").with_attribute(
            "statement",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(entry),
            )])),
        );
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);

        let pretty_value = rows.iter().find_map(|row| match row {
            DetailRow::PrettyAttribute { key, value } if key == "statement" => Some(value),
            _ => None,
        });
        assert!(
            pretty_value.is_some(),
            "expected PrettyAttribute row for statement, got: {rows:?}"
        );
        assert!(
            matches!(
                pretty_value.unwrap().value(),
                crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(_))
            ),
            "PrettyAttribute should retain the list structure behind its typed wrapper"
        );
    }

    #[test]
    fn create_row_scalar_attribute_unchanged() {
        let resource = Resource::new("iam.Role", "test").with_attribute(
            "role_name",
            Value::Concrete(ConcreteValue::String("foo".into())),
        );
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::Attribute { key, .. } if key == "role_name"
            )),
            "scalar attribute should still emit DetailRow::Attribute, got: {rows:?}"
        );
    }

    #[test]
    fn create_row_list_of_strings_emits_pretty_attribute() {
        // list-of-string must route through PrettyAttribute so
        // PrettyValue::render's 80-col threshold can apply.
        let resource = Resource::new("iam.Role", "test").with_attribute(
            "managed_policy_arns",
            Value::Concrete(ConcreteValue::List(vec![
                Value::Concrete(ConcreteValue::String(
                    "arn:aws:iam::aws:policy/Policy1".into(),
                )),
                Value::Concrete(ConcreteValue::String(
                    "arn:aws:iam::aws:policy/Policy2".into(),
                )),
            ])),
        );
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);

        let pretty = rows.iter().find_map(|row| match row {
            DetailRow::PrettyAttribute { key, value } if key == "managed_policy_arns" => {
                Some(value)
            }
            _ => None,
        });
        assert!(
            pretty.is_some(),
            "expected PrettyAttribute row for list-of-string attribute, got: {rows:?}"
        );
        assert!(
            matches!(
                pretty.unwrap().value(),
                crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(_))
            ),
            "PrettyAttribute should retain the list structure behind its typed wrapper"
        );
    }

    #[test]
    fn create_row_empty_list_emits_pretty_attribute() {
        // Pins down `tags = []` behavior — a regression that re-introduces
        // an `!items.is_empty()` guard would silently bypass the routing
        // for empty lists, breaking the formatting-path uniformity.
        let resource = Resource::new("iam.Role", "test")
            .with_attribute("tags", Value::Concrete(ConcreteValue::List(vec![])));
        let effect = Effect::Create(resolved(resource));
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert!(
            rows.iter().any(|row| matches!(
                row,
                DetailRow::PrettyAttribute { key, .. } if key == "tags"
            )),
            "empty list should also emit PrettyAttribute, got: {rows:?}"
        );
    }

    // --- carina#3073: schema-aware Update/Replace renderer ---

    use crate::schema::{
        CompiledAttributeType as AttributeType, CompiledStructField as StructField,
    };

    /// Build a registry whose `iam.Role.policy` attribute is the
    /// IAM-policy-doc shape: a Struct with a Enum `version` and a
    /// `List<Struct{ effect: Enum }>` `statement`. `dsl_aliases`
    /// map the API spelling to the DSL alias, mirroring the real
    /// provider schema (`Allow`↔`allow`, `2012-10-17`↔`2012_10_17`).
    fn iam_policy_registry() -> SchemaRegistry {
        let effect = PatternAttributeType::enum_(
            crate::schema::TypeIdentity::bare("Effect"),
            Some(vec!["Allow".to_string(), "Deny".to_string()]),
            vec![
                ("Allow".to_string(), "allow".to_string()),
                ("Deny".to_string(), "deny".to_string()),
            ],
            None,
            None,
        );
        let version = PatternAttributeType::enum_(
            crate::schema::TypeIdentity::bare("Version"),
            Some(vec!["2012-10-17".to_string(), "2008-10-17".to_string()]),
            vec![
                ("2012-10-17".to_string(), "2012_10_17".to_string()),
                ("2008-10-17".to_string(), "2008_10_17".to_string()),
            ],
            None,
            None,
        );
        let statement = PatternAttributeType::unordered_list(PatternAttributeType::struct_(
            "Statement".to_string(),
            vec![
                PatternStructField::optional("effect", effect).build(),
                PatternStructField::optional("action", PatternAttributeType::string()).build(),
            ],
        ));
        let policy = PatternAttributeType::struct_(
            "PolicyDocument".to_string(),
            vec![
                PatternStructField::optional("version", version).build(),
                PatternStructField::optional("statement", statement).build(),
            ],
        );
        let schema = PatternResourceSchema::new("iam.Role")
            .attribute(PatternAttributeSchema::optional("policy", policy).build())
            .attribute(
                PatternAttributeSchema::optional("description", PatternAttributeType::string())
                    .build(),
            )
            .attribute(
                PatternAttributeSchema::optional("region", PatternAttributeType::string()).build(),
            );
        let mut registry = SchemaRegistry::new();
        registry.insert("", schema.validate().expect("schema fixture must be valid"));
        registry
    }

    fn iam_policy_value(effect: ConcreteValue, version: ConcreteValue) -> Value {
        let mut stmt = indexmap::IndexMap::new();
        stmt.insert("effect".to_string(), Value::Concrete(effect));
        stmt.insert(
            "action".to_string(),
            Value::Concrete(ConcreteValue::String("s3:GetObject".into())),
        );
        let mut policy = indexmap::IndexMap::new();
        policy.insert("version".to_string(), Value::Concrete(version));
        policy.insert(
            "statement".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(stmt),
            )])),
        );
        Value::Concrete(ConcreteValue::Map(policy))
    }

    /// carina#3073: state holds the DSL-alias spelling
    /// (`EnumIdentifier("allow")`/`("2012_10_17")`), desired resolves to
    /// the API-canonical `String("Allow")`/`String("2012-10-17")`. The
    /// schema types both as `Enum` with `dsl_aliases`, so
    /// `type_aware_equal` considers them equal — the renderer must emit
    /// **zero** rows, not a phantom `~ policy` / `~ effect: "allow" →
    /// "Allow"`.
    #[test]
    fn update_with_only_enum_equal_leaves_emits_no_phantom_row() {
        let from: State = State::existing(
            ResourceId::with_identity("iam.Role", "r"),
            [(
                "policy".to_string(),
                iam_policy_value(
                    ConcreteValue::enum_identifier("allow".to_string()),
                    ConcreteValue::enum_identifier("2012_10_17".to_string()),
                ),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("iam.Role", "r").with_attribute(
            "policy",
            iam_policy_value(
                ConcreteValue::String("Allow".into()),
                ConcreteValue::String("2012-10-17".into()),
            ),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["policy".to_string()],
        };
        let registry = iam_policy_registry();
        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Explicit, None, None);
        assert!(
            rows.is_empty(),
            "enum-equal-only policy must produce no phantom row, got: {rows:?}"
        );
    }

    #[test]
    fn update_with_reference_form_equivalent_leaf_emits_no_phantom_row() {
        use crate::provider::ReferenceScope;
        use crate::schema::{ReferenceForm, ReferenceForms, ReferenceTemplate, TypeIdentity};

        let identity = TypeIdentity::new(Some("aws"), ["lambda", "Function"], "Name");
        let attr_type =
            PatternAttributeType::refined_string(Some(identity.clone()), None, None, None);
        let schema = PatternResourceSchema::new("lambda.Permission")
            .attribute(PatternAttributeSchema::optional("function_name", attr_type).build());
        let forms = ReferenceForms::from([(
            identity,
            ReferenceForm::Template {
                long: ReferenceTemplate::new(
                    "arn:{partition}:lambda:{region}:{account}:function:{name}",
                )
                .expect("valid reference template"),
            },
        )]);
        let id = ResourceId::with_provider_identity("aws", "lambda.Permission", "invoke", None);
        let from = State::existing(
            id.clone(),
            HashMap::from([(
                "function_name".to_string(),
                Value::Concrete(ConcreteValue::String(
                    "arn:aws:lambda:us-east-1:123456789012:function:processor".into(),
                )),
            )]),
        );
        let to = Resource::with_provider("aws", "lambda.Permission", "invoke", None)
            .with_attribute(
                "function_name",
                Value::Concrete(ConcreteValue::String("processor".into())),
            );
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("permission-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["function_name".to_string()],
        });
        let historical = HistoricalDisplayAttributes::for_test_plan(&plan);
        let scope = ReferenceScope::available("aws", "us-east-1", "123456789012")
            .expect("fixture scope is valid");
        let witness = crate::schema::ValidatedProviderSchemaWitness::new(
            vec![schema.validate().expect("valid schema")],
            crate::schema::ValidatedConfigSchema::default(),
            forms,
            Vec::new(),
        )
        .expect("valid provider schema witness");
        let mut registry = SchemaRegistry::new();
        registry
            .insert_provider_witness("aws", &witness)
            .expect("reference forms must be admitted with their schema");
        let (registry, provider) = crate::provider::comparison_fixture_with_scope_for_test(
            &registry,
            std::iter::once(&id),
            scope,
        );

        let rows = build_detail_rows_by_instance(
            &plan.effects()[0],
            Some(&registry),
            DetailLevel::Explicit,
            &historical,
            None,
            &provider,
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        )
        .expect("reference-form display must resolve through the provider router");

        assert!(
            rows.is_empty(),
            "equivalent reference emitted rows: {rows:?}"
        );
    }

    #[test]
    fn update_rows_require_a_schema_backed_provider_comparison() {
        let id = ResourceId::with_identity("test.Widget", "example");
        let from = State::existing(
            id,
            HashMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("old".into())),
            )]),
        )
        .with_identifier("widget-id");
        let to = Resource::new("test.Widget", "example")
            .with_attribute("name", Value::Concrete(ConcreteValue::String("new".into())));
        let mut plan = Plan::new();
        plan.add(Effect::Update {
            identifier: crate::effect::fixture_applied_identifier("widget-id"),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["name".to_string()],
        });
        let historical = HistoricalDisplayAttributes::for_test_plan(&plan);

        let error = build_detail_rows_by_instance(
            &plan.effects()[0],
            None,
            DetailLevel::Explicit,
            &historical,
            None,
            &ProviderRouter::new(),
            DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
        )
        .expect_err("an update without a schema/comparison must fail");

        assert!(
            error.to_string().contains("schema"),
            "typed error must identify the missing schema: {error}"
        );
    }

    /// A genuinely-changed sibling (`description`) must still render,
    /// and the enum-equal `policy` must NOT add a phantom row alongside
    /// it. Guards against the fix over-suppressing.
    #[test]
    fn update_real_sibling_change_still_renders_without_enum_phantom() {
        let from: State = State::existing(
            ResourceId::with_identity("iam.Role", "r"),
            [
                (
                    "policy".to_string(),
                    iam_policy_value(
                        ConcreteValue::enum_identifier("allow".to_string()),
                        ConcreteValue::enum_identifier("2012_10_17".to_string()),
                    ),
                ),
                (
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String("old".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("iam.Role", "r")
            .with_attribute(
                "policy",
                iam_policy_value(
                    ConcreteValue::String("Allow".into()),
                    ConcreteValue::String("2012-10-17".into()),
                ),
            )
            .with_attribute(
                "description",
                Value::Concrete(ConcreteValue::String("new".into())),
            );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["policy".to_string(), "description".to_string()],
        };
        let registry = iam_policy_registry();
        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Explicit, None, None);
        assert_eq!(
            rows.len(),
            1,
            "only description should render, got: {rows:?}"
        );
        assert!(
            matches!(&rows[0], DetailRow::Changed { key, .. } if key == "description"),
            "expected description Changed row, got: {rows:?}"
        );
    }

    /// With an empty resource schema, enum-shaped values have no declared enum
    /// aliases, so the shared exact comparison keeps the raw-spelling change.
    #[test]
    fn update_with_empty_schema_uses_exact_comparison() {
        let from: State = State::existing(
            ResourceId::with_identity("iam.Role", "r"),
            [(
                "policy".to_string(),
                iam_policy_value(
                    ConcreteValue::enum_identifier("allow".to_string()),
                    ConcreteValue::enum_identifier("2012_10_17".to_string()),
                ),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("iam.Role", "r").with_attribute(
            "policy",
            iam_policy_value(
                ConcreteValue::String("Allow".into()),
                ConcreteValue::String("2012-10-17".into()),
            ),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["policy".to_string()],
        };
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert!(
            !rows.is_empty(),
            "the empty-schema comparison must still show the raw-spelling diff"
        );
    }

    /// Count/row consistency (carina#3073 Risk): in Full mode the
    /// enum-equal `policy` produces no `~` row, so it must be folded
    /// into the `HiddenUnchanged` tally instead of vanishing. A
    /// schema-blind count would treat `policy` as changed (DifferEq
    /// unequal) and the attribute would be neither rendered nor
    /// counted — the displayed total would not add up.
    #[test]
    fn update_full_mode_counts_enum_equal_attr_as_unchanged() {
        let from: State = State::existing(
            ResourceId::with_identity("iam.Role", "r"),
            [(
                "policy".to_string(),
                iam_policy_value(
                    ConcreteValue::enum_identifier("allow".to_string()),
                    ConcreteValue::enum_identifier("2012_10_17".to_string()),
                ),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("iam.Role", "r").with_attribute(
            "policy",
            iam_policy_value(
                ConcreteValue::String("Allow".into()),
                ConcreteValue::String("2012-10-17".into()),
            ),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["policy".to_string()],
        };
        let registry = iam_policy_registry();
        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Full, None, None);
        // No `~ policy` row, and `policy` is counted as 1 hidden
        // unchanged attribute — the tally adds up.
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, DetailRow::Changed { .. } | DetailRow::MapDiff { .. })),
            "no phantom policy row in Full mode, got: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| matches!(
                r,
                DetailRow::HiddenUnchanged { count } if *count == 1
            )),
            "policy must be counted as 1 hidden unchanged attr, got: {rows:?}"
        );
    }

    /// MapDiff shape (carina#3073 Risk): the IAM fixture exercises the
    /// *list-of-maps* path (sites 3/4). This pins the *Map* path (site
    /// 5 / `compute_map_diff`): a `Map<String, Enum>` attribute
    /// whose only change is an enum-equal value must produce no row.
    #[test]
    fn update_map_of_enum_enum_equal_value_no_phantom() {
        let enum_t = PatternAttributeType::enum_(
            crate::schema::TypeIdentity::bare("Mode"),
            Some(vec!["On".to_string(), "Off".to_string()]),
            vec![
                ("On".to_string(), "on".to_string()),
                ("Off".to_string(), "off".to_string()),
            ],
            None,
            None,
        );
        let map_t = PatternAttributeType::map_with_key(PatternAttributeType::string(), enum_t);
        let schema = PatternResourceSchema::new("x.Thing")
            .attribute(PatternAttributeSchema::optional("modes", map_t).build());
        let mut registry = SchemaRegistry::new();
        registry.insert("", schema.validate().expect("schema fixture must be valid"));

        let mk = |v: ConcreteValue| {
            let mut m = indexmap::IndexMap::new();
            m.insert("a".to_string(), Value::Concrete(v));
            Value::Concrete(ConcreteValue::Map(m))
        };
        let from: State = State::existing(
            ResourceId::with_identity("x.Thing", "t"),
            [(
                "modes".to_string(),
                mk(ConcreteValue::enum_identifier("on".to_string())),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("x.Thing", "t")
            .with_attribute("modes", mk(ConcreteValue::String("On".into())));
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["modes".to_string()],
        };
        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Explicit, None, None);
        assert!(
            rows.is_empty(),
            "enum-equal Map<String,Enum> value must produce no row, got: {rows:?}"
        );
    }

    /// Over-suppression guard (carina#3073): a *genuine* enum change
    /// (`Allow` → `Deny`) under the registry must still render. Proves
    /// the schema-aware path equalizes only enum-equal spellings, not
    /// real enum-value changes.
    #[test]
    fn update_real_enum_change_still_renders_with_registry() {
        let from: State = State::existing(
            ResourceId::with_identity("iam.Role", "r"),
            [(
                "policy".to_string(),
                iam_policy_value(
                    ConcreteValue::enum_identifier("allow".to_string()),
                    ConcreteValue::enum_identifier("2012_10_17".to_string()),
                ),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        // Desired flips effect to the API-canonical `Deny` — a real
        // change, not a spelling alias of `allow`.
        let to = Resource::new("iam.Role", "r").with_attribute(
            "policy",
            iam_policy_value(
                ConcreteValue::String("Deny".into()),
                ConcreteValue::String("2012-10-17".into()),
            ),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["policy".to_string()],
        };
        let registry = iam_policy_registry();
        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Explicit, None, None);
        assert!(
            !rows.is_empty(),
            "a real enum change (allow → Deny) must still render a row"
        );
    }

    /// Count/row consistency, multi-attribute (carina#3073 Risk,
    /// round-2 hardening). One real change (`description`), one
    /// enum-phantom (`policy`), one truly-unchanged (`region`) → in
    /// Full mode exactly 1 rendered `~` row and a `HiddenUnchanged`
    /// of 2 (policy + region), so rendered + hidden == 3 total
    /// attributes. Guards the full tally invariant, not
    /// just `count == 1` in isolation.
    #[test]
    fn update_full_mode_multi_attr_tally_balances() {
        let from: State = State::existing(
            ResourceId::with_identity("iam.Role", "r"),
            [
                (
                    "policy".to_string(),
                    iam_policy_value(
                        ConcreteValue::enum_identifier("allow".to_string()),
                        ConcreteValue::enum_identifier("2012_10_17".to_string()),
                    ),
                ),
                (
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String("old".into())),
                ),
                (
                    "region".to_string(),
                    Value::Concrete(ConcreteValue::String("us-east-1".into())),
                ),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("iam.Role", "r")
            .with_attribute(
                "policy",
                iam_policy_value(
                    ConcreteValue::String("Allow".into()),
                    ConcreteValue::String("2012-10-17".into()),
                ),
            )
            .with_attribute(
                "description",
                Value::Concrete(ConcreteValue::String("new".into())),
            )
            .with_attribute(
                "region",
                Value::Concrete(ConcreteValue::String("us-east-1".into())),
            );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["policy".to_string(), "description".to_string()],
        };
        let registry = iam_policy_registry();
        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Full, None, None);

        let changed_rows = rows
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    DetailRow::Changed { .. }
                        | DetailRow::MapDiff { .. }
                        | DetailRow::ListOfMapsDiff { .. }
                )
            })
            .count();
        let hidden = rows.iter().find_map(|r| match r {
            DetailRow::HiddenUnchanged { count } => Some(*count),
            _ => None,
        });
        assert_eq!(changed_rows, 1, "only description should render: {rows:?}");
        assert_eq!(
            hidden,
            Some(2),
            "policy (phantom) + region (unchanged) must be hidden: {rows:?}"
        );
        // The displayed tally adds up: 1 rendered + 2 hidden == 3
        // total attributes.
        assert_eq!(changed_rows + hidden.unwrap(), 3);
    }

    fn modes_registry() -> SchemaRegistry {
        let mode = PatternAttributeType::enum_(
            crate::schema::TypeIdentity::bare("Mode"),
            Some(vec!["Allow".to_string(), "Deny".to_string()]),
            vec![
                ("Allow".to_string(), "allow".to_string()),
                ("Deny".to_string(), "deny".to_string()),
            ],
            None,
            None,
        );
        let schema = PatternResourceSchema::new("x.Thing").attribute(
            PatternAttributeSchema::optional("modes", PatternAttributeType::unordered_list(mode))
                .build(),
        );
        let mut registry = SchemaRegistry::new();
        registry.insert("", schema.validate().expect("schema fixture must be valid"));
        registry
    }

    #[test]
    fn enum_list_diff_keeps_dotted_string_elements_literal() {
        let attr_type = AttributeType::unordered_list(AttributeType::enum_(
            crate::schema::TypeIdentity::bare("Format"),
            Some(vec!["json".to_string()]),
            Vec::new(),
            None,
            None,
        ));
        let old = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("A.json".into()),
        )]));
        let new = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::String("json".into()),
        )]));

        let diff = compute_string_list_change(
            Some(&(old).to_snapshot()),
            &(new).to_snapshot(),
            Some(&attr_type),
            crate::schema::empty_defs_for_schema_walks(),
        )
        .expect("literal dotted strings must produce a visible list diff");

        assert_eq!(
            diff.removed
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["'A.json'"]
        );
        assert_eq!(
            diff.added
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["'json'"]
        );
    }

    #[test]
    fn enum_list_diff_case_folds_literal_strings_like_the_differ() {
        let attr_type = AttributeType::unordered_list(AttributeType::enum_(
            crate::schema::TypeIdentity::bare("Mode"),
            Some(vec!["Allow".to_string(), "X".to_string(), "Y".to_string()]),
            Vec::new(),
            None,
            None,
        ));
        let old = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::String("allow".into())),
            Value::Concrete(ConcreteValue::String("X".into())),
        ]));
        let new = enum_list(&["Allow", "Y"]);

        let diff = compute_string_list_change(
            Some(&(old).to_snapshot()),
            &(new).to_snapshot(),
            Some(&attr_type),
            crate::schema::empty_defs_for_schema_walks(),
        )
        .expect("X → Y must remain a visible list diff");

        assert_eq!(
            diff.unchanged
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["Allow"]
        );
        assert_eq!(
            diff.removed
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["'X'"]
        );
        assert_eq!(
            diff.added
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["Y"]
        );
    }

    #[test]
    fn enum_list_diff_keeps_each_duplicate_and_cross_shape_display_attached() {
        let attr_type = AttributeType::unordered_list(AttributeType::enum_(
            crate::schema::TypeIdentity::bare("Mode"),
            Some(vec![
                "Allow".to_string(),
                "Deny".to_string(),
                "Legacy".to_string(),
            ]),
            Vec::new(),
            None,
            None,
        ));
        let old = Value::Concrete(ConcreteValue::StringList(vec![
            "allow".into(),
            "legacy".into(),
        ]));
        let new = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::enum_identifier("Allow")),
            Value::Concrete(ConcreteValue::String("allow".into())),
            Value::Concrete(ConcreteValue::enum_identifier("Deny")),
        ]));

        let diff = compute_string_list_change(
            Some(&(old).to_snapshot()),
            &(new).to_snapshot(),
            Some(&attr_type),
            crate::schema::empty_defs_for_schema_walks(),
        )
        .expect("Deny and legacy must produce a visible list diff");

        assert_eq!(
            diff.unchanged
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["Allow", "'allow'"]
        );
        assert_eq!(
            diff.added
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["Deny"]
        );
        assert_eq!(
            diff.removed
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["'legacy'"]
        );
    }

    #[test]
    fn enum_list_diff_preserves_dotted_api_values() {
        for api_value in ["TLSv1.1", "ipsec.1"] {
            let attr_type = AttributeType::unordered_list(AttributeType::enum_(
                crate::schema::TypeIdentity::bare("Protocol"),
                Some(vec![api_value.to_string()]),
                Vec::new(),
                None,
                None,
            ));
            let old = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String(api_value.into()),
            )]));
            let new = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::CanonicalEnum(crate::resource::CanonicalEnumValue::new_for_test(
                    crate::schema::TypeIdentity::bare("Protocol"),
                    api_value,
                )),
            )]));

            assert!(
                compute_string_list_change(
                    Some(&(old).to_snapshot()),
                    &(new).to_snapshot(),
                    Some(&attr_type),
                    crate::schema::empty_defs_for_schema_walks(),
                )
                .is_none(),
                "{api_value} must remain one literal API value"
            );
        }
    }

    #[test]
    fn enum_list_diff_uses_the_same_dsl_fold_as_the_differ() {
        let attr_type = AttributeType::unordered_list(AttributeType::enum_(
            crate::schema::TypeIdentity::bare("Hostname"),
            Some(vec!["FriendlyNameType".to_string()]),
            Vec::new(),
            None,
            Some(crate::schema::DslTransform::StripSuffix("Type".to_string())),
        ));
        let old = enum_list(&["FriendlyNameType"]);
        let new = enum_list(&["FriendlyName"]);

        assert!(
            compute_string_list_change(
                Some(&(old).to_snapshot()),
                &(new).to_snapshot(),
                Some(&attr_type),
                crate::schema::empty_defs_for_schema_walks(),
            )
            .is_none(),
            "the renderer must use the differ's API → DSL → API fold"
        );
    }

    /// Real apply/plan-path element shape for a `List<Enum>`:
    /// both state (lifted by `lift_saved_state_enums`) and
    /// desired (parser-emitted per carina#2986) carry
    /// `ConcreteValue::EnumIdentifier`, NOT `String`. Tests must use
    /// this shape — a `String`-element test passes while the real path
    /// is broken (unit-test-path ≠ apply-path).
    fn enum_list(items: &[&str]) -> Value {
        Value::Concrete(ConcreteValue::List(
            items
                .iter()
                .map(|s| Value::Concrete(ConcreteValue::enum_identifier(s.to_string())))
                .collect(),
        ))
    }

    #[test]
    fn map_string_list_change_resolves_ref_union_member_enum() {
        let mode = AttributeType::enum_(
            crate::schema::TypeIdentity::bare("Mode"),
            Some(vec!["Allow".to_string(), "Deny".to_string()]),
            vec![
                ("Allow".to_string(), "allow".to_string()),
                ("Deny".to_string(), "deny".to_string()),
            ],
            None,
            None,
        );
        let settings = AttributeType::struct_(
            "Settings",
            vec![
                crate::schema::CompiledStructField::optional(
                    "modes",
                    AttributeType::union(vec![AttributeType::ref_("L")]),
                )
                .build(),
            ],
        );
        let defs = std::collections::BTreeMap::from([("L".to_string(), AttributeType::list(mode))]);
        let old_value = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "modes".to_string(),
            enum_list(&["allow"]),
        )])));
        let new_value = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "modes".to_string(),
            enum_list(&["Allow", "Deny"]),
        )])));

        let entries = compute_map_diff_entries(
            Some(&old_value),
            &new_value,
            Some(&settings),
            &defs,
            DetailLevel::Explicit,
        );

        assert_eq!(entries.len(), 1, "expected one nested row: {entries:?}");
        let MapDiffEntryIR::StringListChanged {
            key,
            unchanged,
            added,
            removed,
        } = &entries[0]
        else {
            panic!("expected StringListChanged, got: {entries:?}");
        };
        assert_eq!(key.plain(), "modes");
        assert_eq!(
            unchanged
                .iter()
                .map(RenderedValue::plain)
                .collect::<Vec<_>>(),
            vec!["Allow"]
        );
        assert_eq!(
            added.iter().map(RenderedValue::plain).collect::<Vec<_>>(),
            vec!["Deny"]
        );
        assert!(removed.is_empty(), "no alias-only removal: {removed:?}");
    }

    #[test]
    fn string_list_inner_type_finds_list_through_cyclic_ref_union() {
        let attr_type = AttributeType::union(vec![AttributeType::ref_("L")]);
        let defs = std::collections::BTreeMap::from([(
            "L".to_string(),
            AttributeType::union(vec![
                AttributeType::ref_("L"),
                AttributeType::list(AttributeType::string()),
            ]),
        )]);

        let inner = string_list_inner_type(&attr_type, &defs)
            .expect("the concrete List sibling must remain reachable");

        assert!(matches!(
            inner.shape_ref_free(),
            Ok(crate::schema::Shape::String { .. })
        ));
    }

    /// carina#3075: a `List<Enum>` attribute whose state holds the
    /// DSL-alias spelling (`["allow"]`) and whose desired resolves to
    /// API-canonical (`["Allow", "Deny"]`) — a genuine add of `Deny`
    /// co-occurring with an enum-spelling-only element. The
    /// `compute_string_list_change` set-diff was schema-blind, so it
    /// reported a phantom `- allow / + Allow` alongside the real
    /// `+ Deny`. Schema-aware: only the genuine add must render.
    /// Elements are `EnumIdentifier` (the real runtime shape).
    #[test]
    fn update_string_list_of_enum_only_genuine_add_renders() {
        let registry = modes_registry();
        let from: State = State::existing(
            ResourceId::with_identity("x.Thing", "t"),
            [("modes".to_string(), enum_list(&["allow"]))]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to =
            Resource::new("x.Thing", "t").with_attribute("modes", enum_list(&["Allow", "Deny"]));
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["modes".to_string()],
        };
        let rows = build_detail_rows(&effect, Some(&registry), DetailLevel::Explicit, None, None);
        // Exactly one StringListDiff row, adding only the genuine
        // `Deny` (the `allow`↔`Allow` element is enum-equal → not a
        // phantom add/remove).
        assert_eq!(rows.len(), 1, "expected one row, got: {rows:?}");
        let DetailRow::StringListDiff { added, removed, .. } = &rows[0] else {
            panic!("expected StringListDiff, got: {rows:?}");
        };
        assert!(
            removed.is_empty(),
            "no phantom removal of `allow`, got removed: {removed:?}"
        );
        assert_eq!(
            added.len(),
            1,
            "only the genuine `Deny` add, got added: {added:?}"
        );
        assert!(
            added[0].plain().eq_ignore_ascii_case("deny"),
            "the genuine add is Deny, got: {added:?}"
        );
    }

    /// carina#3258: when `compute_list_of_maps_diff_parts` pairs two
    /// list elements by similarity (because exact-match in Phase 1
    /// failed on ONE field that has a true shape mismatch — e.g.
    /// `String` vs `StringList` — but `format_value` renders both sides
    /// identically), the OTHER unchanged-by-display fields must NOT
    /// appear as `ListOfMapsDiffField::Changed { old, new }` rows
    /// whose `old` and `new` are byte-identical. They must fold into
    /// `hidden_unchanged_count` like genuine unchanged fields.
    ///
    /// Real-world trigger (issue #3258 reproduction): an
    /// `awscc.iam.Role.assume_role_policy_document.statement` element
    /// has a sibling-changed peer added to the list. The existing
    /// (unchanged) OIDC statement reaches the differ with at least one
    /// shape-mismatched field (e.g. `principal.federated` as
    /// `List([String])` on one side and `StringList` on the other),
    /// which makes `Value::semantically_equal` return false and breaks
    /// Phase 1. Phase 2 pairs by similarity. Every other field
    /// `format_value`-renders identically, but the schema-blind
    /// `semantically_equal` says "different" so they all emit phantom
    /// `~ key: X → X` rows.
    #[test]
    fn list_of_maps_modified_drops_display_equal_peer_fields() {
        // `List([String])` vs `StringList(_)` both render as `["x"]`
        // via `format_value` but compare unequal under
        // `semantically_equal` (different discriminants) — the
        // shape mismatch the renderer must hide.
        let mut old_oidc = indexmap::IndexMap::new();
        old_oidc.insert(
            "action".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("sts:AssumeRoleWithWebIdentity".into()),
            )])),
        );
        // The shape-mismatched field that breaks Phase 1 exact match.
        old_oidc.insert(
            "principal_federated".to_string(),
            Value::Concrete(ConcreteValue::StringList(vec![
                "arn:aws:iam::123:oidc-provider/token.example.com"
                    .to_string()
                    .into(),
            ])),
        );

        let mut new_oidc = indexmap::IndexMap::new();
        new_oidc.insert(
            "action".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("sts:AssumeRoleWithWebIdentity".into()),
            )])),
        );
        new_oidc.insert(
            "principal_federated".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String(
                    "arn:aws:iam::123:oidc-provider/token.example.com"
                        .to_string()
                        .into(),
                ),
            )])),
        );

        // A second wholly-new statement so the desired list grows; this
        // is what makes Phase 1's exact-match step actually fail for the
        // OIDC pair (length mismatch never reached — but the per-pair
        // check still runs and fails for the shape-mismatched field).
        let mut new_admin = indexmap::IndexMap::new();
        new_admin.insert(
            "action".to_string(),
            Value::Concrete(ConcreteValue::String("sts:AssumeRole".into())),
        );

        let old_value = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(old_oidc),
        )]));
        let new_value = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Map(new_oidc)),
            Value::Concrete(ConcreteValue::Map(new_admin)),
        ]));

        let (_unchanged, modified, _added, _removed) = compute_list_of_maps_diff_parts(
            Some(&old_value),
            &new_value,
            None,
            crate::schema::empty_defs_for_schema_walks(),
            DetailLevel::Full,
        );

        // The paired OIDC element must NOT report `action` as Changed:
        // both sides render to the same `["sts:AssumeRoleWithWebIdentity"]`
        // string. The renderer cannot honestly mark it as `~`.
        for m in &modified {
            for field in m.fields.as_slice() {
                if let ListOfMapsDiffField::Changed { key, old, new } = field {
                    assert_ne!(
                        old, new,
                        "field `{key}` rendered as Changed with old == new = {old:?}; \
                         a display-equal field must fold into hidden_unchanged_count \
                         instead of emitting a phantom `~ {key}: X → X` row"
                    );
                }
            }
        }
    }

    /// carina#3258 (recursion site): inside `compute_map_diff_entries`,
    /// when `compute_map_diff` flags a key as Changed via schema-blind
    /// `semantically_equal` but the two values `format_value` to the
    /// same string, the renderer must not emit a phantom
    /// `MapDiffEntryIR::Changed { old, new }` with `old == new`.
    #[test]
    fn map_diff_entries_drops_display_equal_changed_keys() {
        // Nested map (the `principal` shape in the issue). One side has
        // a `StringList` value, the other a `List([String])` — display-
        // equal but `semantically_equal` returns false.
        let mut old_principal = indexmap::IndexMap::new();
        old_principal.insert(
            "federated".to_string(),
            Value::Concrete(ConcreteValue::StringList(vec![
                "arn:aws:iam::123:oidc-provider/x".into(),
            ])),
        );
        // A genuinely different sibling key forces the parent map onto
        // the Changed path so the recursion is exercised.
        old_principal.insert(
            "service".to_string(),
            Value::Concrete(ConcreteValue::String("old.example.com".into())),
        );

        let mut new_principal = indexmap::IndexMap::new();
        new_principal.insert(
            "federated".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("arn:aws:iam::123:oidc-provider/x".into()),
            )])),
        );
        new_principal.insert(
            "service".to_string(),
            Value::Concrete(ConcreteValue::String("new.example.com".into())),
        );

        let old_value = Value::Concrete(ConcreteValue::Map(old_principal));
        let new_value = Value::Concrete(ConcreteValue::Map(new_principal));

        let entries = compute_map_diff_entries(
            Some(&old_value),
            &new_value,
            None,
            crate::schema::empty_defs_for_schema_walks(),
            DetailLevel::Full,
        );

        for entry in &entries {
            if let MapDiffEntryIR::Changed { key, old, new, .. } = entry {
                assert_ne!(
                    old, new,
                    "key `{key}` rendered as Changed with old == new = {old:?}; \
                     a display-equal map entry must be suppressed instead of \
                     emitting a phantom `~ {key}: X → X` row"
                );
            }
        }
    }

    /// carina#3258 (top-level attribute site): the same display-equal
    /// guard applies to `DetailRow::Changed` rows emitted directly for
    /// an attribute (not nested inside a list-of-maps / map-diff). A
    /// schema-blind differ that flagged the attribute as changed but
    /// renders both sides identically must fold into the
    /// `HiddenUnchanged` tally rather than emit `~ key: X → X`.
    #[test]
    fn top_level_changed_drops_display_equal_attribute() {
        // Schema-blind: no registry, so `find_changed_attributes`
        // uses `Value::semantically_equal`, which compares
        // `StringList(["x"])` to `List([String("x")])` as unequal even
        // though both `format_value` to `["x"]`.
        let from: State = State::existing(
            ResourceId::with_identity("x.Thing", "t"),
            [(
                "tags".to_string(),
                Value::Concrete(ConcreteValue::StringList(vec!["only-one".into()])),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("x.Thing", "t").with_attribute(
            "tags",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("only-one".into()),
            )])),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["tags".to_string()],
        };
        let rows = build_detail_rows(&effect, None, DetailLevel::Full, None, None);
        for row in &rows {
            if let DetailRow::Changed { key, old, new, .. } = row {
                assert_ne!(
                    old, new,
                    "top-level attribute `{key}` rendered as Changed with old == new = {old:?}"
                );
            }
        }
    }

    /// carina#3258 (negative — secret bypass): every secret value
    /// renders as the literal `(secret)` via `format_value`, so the
    /// display-equal guard would silently hide a secret rotation
    /// (`Secret(A) → Secret(B)`). The guard must explicitly bypass
    /// when either side contains a secret — preserving the pre-fix
    /// "uninformative but visible" `~ key: (secret) → (secret)` row
    /// rather than dropping the change entirely.
    #[test]
    fn top_level_changed_keeps_secret_rotation_visible() {
        let from: State = State::existing(
            ResourceId::with_identity("x.Thing", "t"),
            [(
                "password".to_string(),
                Value::Deferred(DeferredValue::Secret(
                    crate::resource::SecretPayload::from_observation(Value::Concrete(
                        ConcreteValue::String("old-secret".into()),
                    )),
                )),
            )]
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to = Resource::new("x.Thing", "t").with_attribute(
            "password",
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("new-secret".into()),
                )),
            )),
        );
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["password".to_string()],
        };
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert!(
            rows.iter().any(|r| matches!(
                r,
                DetailRow::Changed { key, .. } if key == "password"
            )),
            "secret rotation must still produce a Changed row, got: {rows:?}"
        );
    }

    /// carina#3258 (regression caught from real-infra repro): when a
    /// paired list-of-maps element has nested-map peer fields
    /// (`condition`, `principal`) whose every child entry is itself a
    /// display-equal phantom suppressed by the inner
    /// `compute_map_diff_entries`, the *parent* must NOT push a
    /// `NestedMapChanged { entries: [] }` row whose only visible
    /// output is `~ key:` with an empty body. Fold such empty nested
    /// fields into the per-element hidden-unchanged count.
    #[test]
    fn list_of_maps_modified_drops_empty_nested_map_field() {
        // Inner map whose only "change" is a shape mismatch that
        // collapses to display-equal under the phantom guard.
        let mut old_condition = indexmap::IndexMap::new();
        old_condition.insert(
            "string_equals".to_string(),
            Value::Concrete(ConcreteValue::StringList(vec!["x".into()])),
        );
        let mut new_condition = indexmap::IndexMap::new();
        new_condition.insert(
            "string_equals".to_string(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("x".into()),
            )])),
        );

        // The whole statement mirrors the real OIDC repro: many
        // shared fields (`sid`, `effect`, `action`) drive Phase 2
        // similarity high enough to pair; the `condition` nested map
        // is the all-phantom field that triggers the bug.
        let mut old_stmt = indexmap::IndexMap::new();
        old_stmt.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("shared".into())),
        );
        old_stmt.insert(
            "effect".to_string(),
            Value::Concrete(ConcreteValue::String("Allow".into())),
        );
        old_stmt.insert(
            "condition".to_string(),
            Value::Concrete(ConcreteValue::Map(old_condition)),
        );

        let mut new_stmt = indexmap::IndexMap::new();
        new_stmt.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("shared".into())),
        );
        new_stmt.insert(
            "effect".to_string(),
            Value::Concrete(ConcreteValue::String("Allow".into())),
        );
        new_stmt.insert(
            "condition".to_string(),
            Value::Concrete(ConcreteValue::Map(new_condition)),
        );

        let old_value = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(old_stmt),
        )]));
        let new_value = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(new_stmt),
        )]));

        let (_unchanged, modified, _added, _removed) = compute_list_of_maps_diff_parts(
            Some(&old_value),
            &new_value,
            None,
            crate::schema::empty_defs_for_schema_walks(),
            DetailLevel::Full,
        );

        for m in &modified {
            for field in m.fields.as_slice() {
                if let ListOfMapsDiffField::NestedMapChanged { key, entries } = field {
                    assert!(
                        !entries.is_empty(),
                        "nested-map field `{key}` rendered with empty entries; \
                         an all-phantom nested map must fold into hidden_unchanged_count, \
                         not push a `~ {key}:` header with no children"
                    );
                }
            }
        }
    }

    /// carina#3258 (negative — secret bypass at map-diff site):
    /// mirrors `top_level_changed_keeps_secret_rotation_visible` at
    /// `compute_map_diff_entries`. A nested `Secret(A) → Secret(B)`
    /// inside a `MapDiff` must not be silently dropped.
    #[test]
    fn map_diff_entries_keeps_secret_rotation_visible() {
        let mut old_map = indexmap::IndexMap::new();
        old_map.insert(
            "password".to_string(),
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("old".into()),
                )),
            )),
        );
        let mut new_map = indexmap::IndexMap::new();
        new_map.insert(
            "password".to_string(),
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::String("new".into()),
                )),
            )),
        );
        let old_value = Value::Concrete(ConcreteValue::Map(old_map));
        let new_value = Value::Concrete(ConcreteValue::Map(new_map));
        let entries = compute_map_diff_entries(
            Some(&old_value),
            &new_value,
            None,
            crate::schema::empty_defs_for_schema_walks(),
            DetailLevel::Full,
        );
        assert!(
            entries.iter().any(|e| matches!(
                e,
                MapDiffEntryIR::Changed { key, .. } if key.raw() == "password"
            )),
            "secret rotation under a map-diff must still produce a Changed entry, got: {entries:?}"
        );
    }

    /// carina#3258 (negative — secret bypass at list-of-maps site):
    /// mirrors the above for `compute_list_of_maps_diff_parts`. Two
    /// statements paired by similarity where the unchanged-by-display
    /// peer holds a rotated secret must keep that peer as a Changed
    /// field, not fold into the hidden-count.
    #[test]
    fn list_of_maps_modified_keeps_secret_rotation_visible() {
        let secret_old = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("old".into()),
            )),
        ));
        let secret_new = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("new".into()),
            )),
        ));

        // Same `sid` on both sides so the similarity score is positive → Phase 2
        // pairs them. A different `effect` key forces Phase 1
        // exact-match to fail so the pair is *modified*, not unchanged.
        let mut old_stmt = indexmap::IndexMap::new();
        old_stmt.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("shared".into())),
        );
        old_stmt.insert(
            "effect".to_string(),
            Value::Concrete(ConcreteValue::String("Allow".into())),
        );
        old_stmt.insert("password".to_string(), secret_old);

        let mut new_stmt = indexmap::IndexMap::new();
        new_stmt.insert(
            "sid".to_string(),
            Value::Concrete(ConcreteValue::String("shared".into())),
        );
        new_stmt.insert(
            "effect".to_string(),
            Value::Concrete(ConcreteValue::String("Deny".into())),
        );
        new_stmt.insert("password".to_string(), secret_new);

        let old_value = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(old_stmt),
        )]));
        let new_value = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(new_stmt),
        )]));

        let (_unchanged, modified, _added, _removed) = compute_list_of_maps_diff_parts(
            Some(&old_value),
            &new_value,
            None,
            crate::schema::empty_defs_for_schema_walks(),
            DetailLevel::Full,
        );

        let password_changed = modified.iter().any(|m| {
            m.fields
                .as_slice()
                .iter()
                .any(|f| matches!(f, ListOfMapsDiffField::Changed { key, .. } if key.raw() == "password"))
        });
        assert!(
            password_changed,
            "secret rotation as a paired-element peer must keep its Changed field, got: {modified:?}"
        );
    }

    /// carina#3722: a newly inserted statement that appears first must not
    /// steal the only old statement from a more-similar modified statement.
    #[test]
    fn list_of_maps_best_first_pairing_prevents_greedy_steal() {
        let string = |value: &str| Value::Concrete(ConcreteValue::String(value.to_string().into()));
        let strings = |values: &[&str]| {
            Value::Concrete(ConcreteValue::List(
                values.iter().map(|value| string(value)).collect(),
            ))
        };
        let statement = |sid: &str, action: &[&str], resource: &[&str]| {
            Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
                ("sid".to_string(), string(sid)),
                ("effect".to_string(), string("Allow")),
                ("action".to_string(), strings(action)),
                ("resource".to_string(), strings(resource)),
            ])))
        };

        let old_value = Value::Concrete(ConcreteValue::List(vec![statement(
            "ManagePublishStackRoles",
            &["iam:CreateRole", "iam:DeleteRole"],
            &[
                "arn:aws:iam::*:role/carina-registry-publish-api-task",
                "arn:aws:iam::*:role/carina-registry-policy-write",
            ],
        )]));
        let new_value = Value::Concrete(ConcreteValue::List(vec![
            statement(
                "ECRRepository",
                &["ecr:CreateRepository"],
                &["arn:aws:ecr:*:*:repository/carina-registry-publish-api"],
            ),
            statement(
                "ManagePublishStackRoles",
                &["iam:CreateRole", "iam:DeleteRole"],
                &[
                    "arn:aws:iam::*:role/carina-registry-publish-api-task",
                    "arn:aws:iam::*:role/carina-registry-policy-write",
                    "arn:aws:iam::*:role/carina-registry-publish-api-execution",
                ],
            ),
        ]));

        let (_unchanged, modified, added, removed) = compute_list_of_maps_diff_parts(
            Some(&old_value),
            &new_value,
            None,
            crate::schema::empty_defs_for_schema_walks(),
            DetailLevel::Full,
        );

        assert_eq!(
            added.len(),
            1,
            "expected only the inserted statement: {added:?}"
        );
        assert!(
            removed.is_empty(),
            "old statement must be paired: {removed:?}"
        );
        assert_eq!(
            modified.len(),
            1,
            "expected the role statement modification"
        );
        assert!(
            !modified[0].fields.as_slice().iter().any(
                |field| matches!(field, ListOfMapsDiffField::Changed { key, .. } if key.raw() == "sid")
            ),
            "the modified statement must retain its sid: {:?}",
            modified[0]
        );
    }

    /// carina#3736 finding 2: similarity uses the element schema too,
    /// not only the exact-match phase surrounding it.
    #[test]
    fn list_of_maps_similarity_pairs_enum_alias_fields_with_schema() {
        let enum_type = |name: &str, api: &str, dsl: &str| {
            AttributeType::enum_(
                crate::schema::TypeIdentity::bare(name),
                Some(vec![api.to_string()]),
                vec![(api.to_string(), dsl.to_string())],
                None,
                None,
            )
        };
        let element_type = AttributeType::struct_(
            "Statement",
            vec![
                StructField::optional("effect", enum_type("Effect", "Allow", "allow")).build(),
                StructField::optional("mode", enum_type("Mode", "Enabled", "enabled")).build(),
                StructField::optional("scope", enum_type("Scope", "Regional", "regional")).build(),
                StructField::optional("description", AttributeType::string()).build(),
            ],
        );
        let list_type = AttributeType::unordered_list(element_type);
        let old_item = Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
            (
                "effect".to_string(),
                Value::Concrete(ConcreteValue::enum_identifier("allow")),
            ),
            (
                "mode".to_string(),
                Value::Concrete(ConcreteValue::enum_identifier("enabled")),
            ),
            (
                "scope".to_string(),
                Value::Concrete(ConcreteValue::enum_identifier("regional")),
            ),
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("before".into())),
            ),
        ])));
        let new_item = Value::Concrete(ConcreteValue::Map(indexmap::IndexMap::from([
            (
                "effect".to_string(),
                Value::Concrete(ConcreteValue::String("Allow".into())),
            ),
            (
                "mode".to_string(),
                Value::Concrete(ConcreteValue::String("Enabled".into())),
            ),
            (
                "scope".to_string(),
                Value::Concrete(ConcreteValue::String("Regional".into())),
            ),
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            ),
        ])));
        let old_value = Value::Concrete(ConcreteValue::List(vec![old_item]));
        let new_value = Value::Concrete(ConcreteValue::List(vec![new_item]));

        let (_unchanged, modified, added, removed) = compute_list_of_maps_diff_parts(
            Some(&old_value),
            &new_value,
            Some(&list_type),
            crate::schema::empty_defs_for_schema_walks(),
            DetailLevel::Full,
        );

        assert!(
            added.is_empty(),
            "schema-equivalent enum fields must pair: {added:?}"
        );
        assert!(
            removed.is_empty(),
            "schema-equivalent enum fields must pair: {removed:?}"
        );
        assert_eq!(
            modified.len(),
            1,
            "the genuine sibling change must remain visible"
        );
        assert_eq!(modified[0].fields.as_slice().len(), 1);
        assert!(matches!(
            &modified[0].fields.as_slice()[0],
            ListOfMapsDiffField::Changed { key, .. } if key.raw() == "description"
        ));
    }

    /// With an empty resource schema, the shared exact comparison has no enum
    /// aliases to canonicalize, so the raw-spelling list change remains.
    #[test]
    fn update_string_list_of_enum_with_empty_schema_uses_exact_comparison() {
        let from: State = State::existing(
            ResourceId::with_identity("x.Thing", "t"),
            [("modes".to_string(), enum_list(&["allow"]))]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
        );
        let to =
            Resource::new("x.Thing", "t").with_attribute("modes", enum_list(&["Allow", "Deny"]));
        let effect = Effect::Update {
            identifier: crate::effect::fixture_applied_identifier(
                from.id.identity_display().to_string(),
            ),
            from: Box::new((from).to_snapshot()),
            to: resolved(to),
            changed_attributes: vec!["modes".to_string()],
        };
        let rows = build_detail_rows(&effect, None, DetailLevel::Explicit, None, None);
        assert_eq!(rows.len(), 1, "expected one row, got: {rows:?}");
        let DetailRow::StringListDiff { added, removed, .. } = &rows[0] else {
            panic!("expected StringListDiff, got: {rows:?}");
        };
        // Exact comparison: `allow` (state) is not in the new raw set
        // {`Allow`,`Deny`} → removed; both `Allow` and `Deny` are not
        // in the old raw set {`allow`} → added.
        assert_eq!(
            removed.iter().map(RenderedValue::plain).collect::<Vec<_>>(),
            vec!["allow"],
            "exact-comparison removal"
        );
        assert_eq!(
            added.iter().map(RenderedValue::plain).collect::<Vec<_>>(),
            vec!["Allow", "Deny"],
            "exact-comparison additions"
        );
    }
}

#[cfg(test)]
#[path = "detail_rows_observed_secret_tests.rs"]
mod observed_api_tests;
