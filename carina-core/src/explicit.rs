//! Per-resource user-authored field tree.
//!
//! `ExplicitFields` records which fields the user explicitly wrote in
//! their `.crn` for a resource. The differ projects the actual-state
//! through this tree before computing diffs so server-side default
//! fields the user never authored stop appearing as spurious removals.
//!
//! See `notes/specs/2026-05-10-explicit-fields-design.md`.

use crate::diff_helpers::{list_element_type, map_entry_subtype};
use crate::differ::{ComparisonContext, ReferenceEquality};
use crate::effect::ReleaseListKeysEffect;
use crate::provider::SentDesiredAttributes;
use crate::resource::knowledge::{Classification, KnowledgeContext};
use crate::resource::{
    CanonicalComparisonAttributes, ConcreteValue, ListElementPairing, MaskedComparisonAttributes,
    Resource, ResourceId, SnapshotValue, StateValueLeaf, Value, pair_list_elements,
    pair_list_elements_with_uniqueness,
};
use crate::schema::{
    CompiledAttributeType as AttributeType, CompiledResourceSchema as ResourceSchema, FieldName,
    empty_defs_for_schema_walks,
};
use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// A non-empty set of non-empty field paths. Paths contain field names and map
/// keys (including empty strings), never list indices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PendingPaths(BTreeSet<Vec<String>>);

impl PendingPaths {
    /// Construct a validated, non-empty set of non-empty field paths.
    pub fn try_new(paths: impl IntoIterator<Item = Vec<String>>) -> Option<Self> {
        let paths: BTreeSet<_> = paths.into_iter().collect();
        (!paths.is_empty() && paths.iter().all(|path| !path.is_empty())).then_some(Self(paths))
    }

    pub fn iter(&self) -> impl Iterator<Item = &[String]> {
        self.0.iter().map(Vec::as_slice)
    }

    fn union(mut self, other: Self) -> Self {
        self.0.extend(other.0);
        self
    }
}

impl<'de> Deserialize<'de> for PendingPaths {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let paths = BTreeSet::<Vec<String>>::deserialize(deserializer)?;
        Self::try_new(paths).ok_or_else(|| {
            D::Error::custom("pending paths must be a non-empty set of non-empty field paths")
        })
    }
}

/// Tree describing which fields the user explicitly wrote in their
/// `.crn` for this resource. Each variant corresponds to a `Value`
/// shape:
///
/// - `Leaf`: the user wrote this position as a scalar value (or as an
///   opaque value with no nested authoring information). Treated as
///   "user wrote the whole thing"; projection keeps the value intact.
/// - `Struct`: the user wrote a struct here. Only the listed
///   `children` are user-authored; struct fields not listed are
///   server-only and are removed by projection.
/// - `List`: the user wrote a list of structs here. `element` is the
///   union of authoring across all elements.
/// - `ListElements`: one authoring tree per element, indexed by the
///   stored list in the same state row.
/// - `Unrecorded`: no authoring record for this position. See the
///   per-variant doc on `Unrecorded` and carina#3280 for the
///   motivation — splitting it off from `Struct { children: {} }`
///   removes the runtime convention previously needed to
///   disambiguate "legacy-corrupt row" from "user wrote `{}`".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ExplicitFields {
    #[default]
    Leaf,
    Struct {
        children: HashMap<String, ExplicitFields>,
    },
    List {
        element: Box<ExplicitFields>,
    },
    /// Per-element authoring records indexed by the stored list value
    /// in the same state row. This does not provide identity across
    /// provider reads; plan-time list pairing selects the stored index.
    ListElements {
        elements: Vec<ExplicitFields>,
    },
    /// No authoring record for this position. A root projection passes
    /// attributes through unchanged, and a nested field/value projection
    /// treats it like `Leaf`. A uniquely paired `ListElements` entry is
    /// different: its parent drops that whole element as server-added only
    /// when the element does not match the current desired list. Used as the
    /// marker for an unknown authoring record. A later desired-backed state
    /// write can seed it from current
    /// desired keys without treating provider-returned keys as authored.
    Unrecorded,
}

/// Resource-rooted removals that have not yet been confirmed. List traversal
/// never adds an index: e.g. `["rules", "description"]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PendingRemovals(PendingPaths);

impl PendingRemovals {
    pub fn try_new(paths: impl IntoIterator<Item = Vec<String>>) -> Option<Self> {
        PendingPaths::try_new(paths).map(Self)
    }

    pub fn iter(&self) -> impl Iterator<Item = &[String]> {
        self.0.iter()
    }
}

/// Owns both persisted authoring records. State writeback and state decoding
/// establish the pair; comparison and display readers use [`Self::view`].
///
/// Raw authoring cannot be installed independently of pending removals.
///
/// ```compile_fail,E0451
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// let stored = StoredExplicit {
///     explicit: ExplicitFields::Leaf,
///     pending_removals: None,
/// };
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// let stored: StoredExplicit = ExplicitFields::Leaf.into();
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::explicit::StoredExplicit;
/// let _ = StoredExplicit::for_new_row().explicit;
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::explicit::StoredExplicit;
/// let _ = StoredExplicit::for_new_row().pending_removals;
/// ```
///
/// Neither record can be extracted independently, including from a clone.
///
/// ```compile_fail,E0624
/// use carina_core::explicit::StoredExplicit;
/// let stored = StoredExplicit::for_new_row();
/// let _ = stored.clone().explicit();
/// ```
///
/// ```compile_fail,E0624
/// use carina_core::explicit::StoredExplicit;
/// let stored = StoredExplicit::for_new_row();
/// let _ = stored.clone().pending_removals();
/// ```
///
/// Raw constructors are confined to core, including test-support builds.
///
/// ```compile_fail,E0624
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// let _ = StoredExplicit::from_authored(ExplicitFields::Leaf);
/// ```
///
/// ```compile_fail,E0624
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// let _ = StoredExplicit::from_decoded_records(ExplicitFields::Leaf, None);
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// let _ = StoredExplicit::from_records_for_test(ExplicitFields::Leaf, None);
/// ```
///
/// There are no reference conversions or deserialization shortcuts to one record.
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// fn raw(stored: &StoredExplicit) -> &ExplicitFields {
///     AsRef::<ExplicitFields>::as_ref(stored)
/// }
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// fn raw(stored: &StoredExplicit) -> &ExplicitFields {
///     std::borrow::Borrow::<ExplicitFields>::borrow(stored)
/// }
/// ```
///
/// ```compile_fail,E0614
/// use carina_core::explicit::StoredExplicit;
/// let raw = *StoredExplicit::for_new_row();
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// let raw: ExplicitFields = StoredExplicit::for_new_row().into();
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::StoredExplicit;
/// let stored: StoredExplicit = serde_json::from_str("{}").unwrap();
/// ```
///
/// Complete-row decoding and serialization retain the pair, including after
/// cloning and mutating list authoring. The state JSON keys stay unchanged.
///
/// ```
/// use carina_core::{explicit::StoredExplicit, state_document::DecodedResourceState};
/// use serde_json::json;
/// assert!(StoredExplicit::for_new_row().is_empty());
/// assert_eq!(serde_json::to_value(StoredExplicit::for_new_row()).unwrap(), json!({}));
/// let row: DecodedResourceState = serde_json::from_value(json!({
///     "resource_type": "test.Resource", "identity": "example", "provider": "mock",
///     "current": {"kind": "none"},
///     "explicit": {"kind": "struct", "children": {
///         "rules": {"kind": "list-elements", "elements": [{"kind": "leaf"}]}
///     }},
///     "pending_removals": [["rules", "description"]]
/// })).unwrap();
/// let mut cloned = row.stored_explicit.clone();
/// cloned.demote_list_elements_to_union();
/// assert!(!cloned.is_empty());
/// assert_eq!(cloned.view().has_root_child("rules"), Some(true));
/// assert_eq!(serde_json::to_value(&cloned).unwrap(), json!({
///     "explicit": {"kind": "struct", "children": {
///         "rules": {"kind": "list", "element": {"kind": "leaf"}}
///     }},
///     "pending_removals": [["rules", "description"]]
/// }));
/// let pending_only: DecodedResourceState = serde_json::from_value(json!({
///     "resource_type": "test.Resource", "identity": "example", "provider": "mock",
///     "current": {"kind": "none"}, "pending_removals": [["tags"]]
/// })).unwrap();
/// assert!(!pending_only.stored_explicit.is_empty());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredExplicit {
    #[serde(skip_serializing_if = "is_default_explicit")]
    explicit: ExplicitFields,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_removals: Option<PendingRemovals>,
}

impl StoredExplicit {
    /// Initialize metadata for a new state row before desired-backed writeback.
    pub fn for_new_row() -> Self {
        Self::from_authored(ExplicitFields::default())
    }

    fn from_authored(explicit: ExplicitFields) -> Self {
        Self {
            explicit,
            pending_removals: None,
        }
    }

    pub(crate) fn from_decoded_records(
        explicit: ExplicitFields,
        pending_removals: Option<PendingRemovals>,
    ) -> Self {
        Self {
            explicit,
            pending_removals,
        }
    }

    /// Read authored fields together with all pending removals.
    pub fn view(&self) -> ExplicitFieldsView {
        ExplicitFieldsView::new(&self.explicit, self.pending_removals.as_ref())
    }

    /// Whether neither authoring metadata nor pending removals are recorded.
    /// A recorded empty struct is not empty: it records a desired-backed write.
    pub fn is_empty(&self) -> bool {
        self.has_default_authoring() && self.pending_removals().is_none()
    }

    /// Whether authoring is the default opaque leaf, independently of removals.
    /// Used when identifying the minimal shell that retains deposed instances.
    pub fn has_default_authoring(&self) -> bool {
        is_default_explicit(self.explicit())
    }

    /// Borrow the authored record for core-owned writer reconciliation.
    pub(crate) fn explicit(&self) -> &ExplicitFields {
        &self.explicit
    }

    /// Borrow unconfirmed removals for core-owned writer reconciliation.
    pub(crate) fn pending_removals(&self) -> Option<&PendingRemovals> {
        self.pending_removals.as_ref()
    }

    /// Discard stored list indices after a read with no desired resource.
    /// Pending removals remain attached to the same record.
    pub fn demote_list_elements_to_union(&mut self) {
        self.explicit = demote_list_elements_to_union(&self.explicit);
    }

    /// Seed an unknown authoring record without changing its pending removals.
    /// A known record is retained when a persisted continuation is re-pended.
    pub fn seed_unrecorded_from_read_resource_for_stored_values<
        S,
        D,
        P: StateValueLeaf,
        R: ReferenceEquality,
    >(
        &mut self,
        resource: &Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >,
        stored_attributes: &BTreeMap<String, Value<P>>,
        schema: Option<&ResourceSchema>,
        comparison: &ComparisonContext<'_, R>,
    ) {
        if matches!(self.explicit, ExplicitFields::Unrecorded) {
            self.explicit = build_from_read_resource_for_stored_values(
                resource,
                stored_attributes,
                schema,
                comparison,
            );
        }
    }

    /// Release matching stored list entries using a typed effect capability.
    /// Provider values and pending removals are retained. Invalid alignment
    /// returns an error before changing either authoring record.
    pub fn release_list_keys<P: StateValueLeaf>(
        &mut self,
        release: ReleaseListKeysEffect<'_>,
        key_field: &FieldName,
        stored_elements: &[Value<P>],
    ) -> Result<(), String> {
        let id = release.id();
        let attribute = release.attribute();
        let ExplicitFields::Struct { children } = &mut self.explicit else {
            return Err(format!(
                "cannot release keyed list entries for {id}.{attribute}: root authoring record is not a struct"
            ));
        };
        let Some(authoring) = children.get_mut(attribute) else {
            return Ok(());
        };
        if let ExplicitFields::ListElements { elements } = authoring
            && elements.len() != stored_elements.len()
        {
            return Err(format!(
                "cannot release keyed list entries for {id}.{attribute}: authoring record has {} elements but stored list has {}",
                elements.len(),
                stored_elements.len(),
            ));
        }
        if !matches!(authoring, ExplicitFields::ListElements { .. }) {
            let element_authoring = match authoring.clone() {
                ExplicitFields::List { element } => *element,
                ExplicitFields::Unrecorded => ExplicitFields::Unrecorded,
                ExplicitFields::Leaf | ExplicitFields::Struct { .. } => authoring.clone(),
                ExplicitFields::ListElements { .. } => unreachable!("matched above"),
            };
            *authoring = ExplicitFields::ListElements {
                elements: vec![element_authoring; stored_elements.len()],
            };
        }
        let ExplicitFields::ListElements { elements } = authoring else {
            unreachable!("normalized to ListElements")
        };
        let released = release
            .keys()
            .iter()
            .map(|key| key.key())
            .collect::<HashSet<_>>();
        for (stored, explicit) in stored_elements.iter().zip(elements.iter_mut()) {
            let Value::Concrete(ConcreteValue::Map(fields)) = stored else {
                continue;
            };
            let Some(Value::Concrete(ConcreteValue::String(key))) = fields.get(key_field.as_str())
            else {
                continue;
            };
            if released.contains(key.expose_plaintext()) {
                *explicit = ExplicitFields::Unrecorded;
            }
        }
        Ok(())
    }
}

fn is_default_explicit(explicit: &ExplicitFields) -> bool {
    matches!(explicit, ExplicitFields::Leaf)
}

/// Prior stored values and authoring records carried into state writeback.
/// The authoring pair cannot be supplied as separately replaceable records.
///
/// ```compile_fail,E0560
/// use carina_core::explicit::{ExplicitFields, PriorStoredAuthoring};
/// use carina_core::resource::Value;
/// use std::collections::BTreeMap;
/// let attributes = BTreeMap::<String, Value>::new();
/// let _ = PriorStoredAuthoring {
///     attributes: &attributes,
///     explicit: &ExplicitFields::Leaf,
///     pending_removals: None,
/// };
/// ```
///
/// ```compile_fail,E0609
/// use carina_core::explicit::{ExplicitFields, PriorStoredAuthoring};
/// use carina_core::resource::StateValueLeaf;
/// fn replace<P: StateValueLeaf>(prior: &mut PriorStoredAuthoring<'_, P>) {
///     prior.explicit = &ExplicitFields::Leaf;
/// }
/// ```
///
/// ```compile_fail,E0609
/// use carina_core::explicit::PriorStoredAuthoring;
/// use carina_core::resource::StateValueLeaf;
/// fn replace<P: StateValueLeaf>(prior: &mut PriorStoredAuthoring<'_, P>) {
///     prior.pending_removals = None;
/// }
/// ```
///
/// The carried-read implementation is also confined to core; public writeback
/// builders take this complete prior record.
///
/// ```compile_fail,E0603
/// use carina_core::explicit::build_carried_from_resource_for_stored_values;
/// ```
pub struct PriorStoredAuthoring<'a, P: StateValueLeaf> {
    pub attributes: &'a BTreeMap<String, Value<P>>,
    pub stored_explicit: &'a StoredExplicit,
}

/// Evidence establishing the authoring records for a desired-backed row write.
#[derive(Debug, Clone)]
pub enum DesiredAuthoringBasis<'a> {
    Sent(SentDesiredAttributes<'a>),
    DesiredRead,
    CarriedRead,
}

/// Transient reader view combining authored fields and pending removals.
/// It cannot be serialized as a state row. All comparison and display readers
/// obtain pending field visibility and whole-list retry semantics through
/// [`StoredExplicit::view`].
///
/// Raw authoring alone cannot be converted into a reader view.
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let view: ExplicitFieldsView = ExplicitFields::Leaf.into();
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let view: ExplicitFieldsView = (&ExplicitFields::Leaf).into();
/// ```
///
/// ```compile_fail,E0308
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let view = ExplicitFieldsView::from(ExplicitFields::Leaf);
/// ```
///
/// ```compile_fail,E0308
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let view = ExplicitFieldsView::from(&ExplicitFields::Leaf);
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let view = ExplicitFieldsView::try_from(ExplicitFields::Leaf);
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let view: ExplicitFieldsView = (&ExplicitFields::Leaf).try_into().unwrap();
/// ```
///
/// ```compile_fail,E0624
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let raw = ExplicitFields::Leaf;
/// let view = ExplicitFieldsView::new(&raw, None);
/// ```
///
/// Views cannot be persisted as authoring records.
///
/// ```compile_fail,E0599
/// use carina_core::explicit::ExplicitFieldsView;
/// fn persist(view: &ExplicitFieldsView) {
///     let _ = view.to_stored();
/// }
/// ```
///
/// A view has no public variants or constructor from raw authoring alone.
///
/// ```compile_fail,E0599
/// use carina_core::explicit::ExplicitFieldsView;
/// let view = ExplicitFieldsView::Leaf;
/// ```
///
/// ```compile_fail,E0223
/// use carina_core::explicit::ExplicitFieldsView;
/// let view = ExplicitFieldsView::Struct { children: Default::default() };
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::explicit::{ExplicitFields, ExplicitFieldsView};
/// let view = ExplicitFieldsView::from_desired(ExplicitFields::Leaf);
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::explicit::ExplicitFields;
/// let view = ExplicitFields::Leaf.view();
/// ```
///
/// ```compile_fail,E0451
/// use carina_core::explicit::ExplicitFieldsView;
/// let view = ExplicitFieldsView { node: unreachable!() };
/// ```
///
/// ```compile_fail,E0616
/// use carina_core::explicit::StoredExplicit;
/// let mut view = StoredExplicit::for_new_row().view().clone();
/// view.node = unreachable!();
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::explicit::ExplicitFieldsView;
/// let view = ExplicitFieldsView::default();
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::ExplicitFieldsView;
/// let view: ExplicitFieldsView = serde_json::from_str(r#"{"kind":"leaf"}"#).unwrap();
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::StoredExplicit;
/// let encoded = serde_json::to_value(StoredExplicit::for_new_row().view()).unwrap();
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::explicit::{ExplicitFields, StoredExplicit};
/// let raw: ExplicitFields = StoredExplicit::for_new_row().view().into();
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplicitFieldsView {
    pub(crate) node: ExplicitFieldsViewNode,
}

/// A row's authoring lookup, including a row with no recorded authoring.
#[derive(Debug, Clone)]
pub(crate) struct PriorAuthoring<'a> {
    view: Option<Cow<'a, ExplicitFieldsView>>,
}

impl<'a> PriorAuthoring<'a> {
    /// Adapt the legacy public differ input to the row authoring requirement.
    pub(crate) fn from_public_diff_input(view: Option<&'a ExplicitFieldsView>) -> Self {
        Self {
            view: view.map(Cow::Borrowed),
        }
    }

    pub(crate) fn from_plan(
        records: &'a HashMap<ResourceId, ExplicitFieldsView>,
        id: &ResourceId,
    ) -> Self {
        Self {
            view: records.get(id).map(Cow::Borrowed),
        }
    }

    pub(crate) fn from_observation_state<S, V: crate::resource::PlanValueKind>(
        state: &'a crate::value::ObservationState,
        plan: &crate::plan::Plan<S, V>,
        id: &ResourceId,
    ) -> Self {
        Self {
            view: state.authoring_for_update(plan, id).map(Cow::Owned),
        }
    }

    pub(crate) fn after_keyed_release_filter(view: &'a ExplicitFieldsView) -> Self {
        Self {
            view: Some(Cow::Borrowed(view)),
        }
    }

    pub(crate) fn view(&self) -> Option<&ExplicitFieldsView> {
        self.view.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn without_record_for_test() -> Self {
        Self { view: None }
    }
}

impl ExplicitFieldsView {
    pub(crate) fn new(explicit: &ExplicitFields, pending: Option<&PendingRemovals>) -> Self {
        Self {
            node: ExplicitFieldsViewNode::new(explicit, pending),
        }
    }

    /// Whether a struct root contains `name`, including pending removals.
    /// Returns `None` when the root is not a struct.
    ///
    /// ```
    /// use carina_core::state_document::DecodedResourceState;
    ///
    /// let row: DecodedResourceState = serde_json::from_value(serde_json::json!({
    ///     "resource_type": "test.Resource", "identity": "example", "provider": "mock",
    ///     "current": {"kind": "none"},
    ///     "explicit": {"kind": "struct", "children": {"name": {"kind": "leaf"}}},
    ///     "pending_removals": [["tags"]]
    /// })).unwrap();
    /// let view = row.stored_explicit.view();
    /// assert_eq!(view.has_root_child("name"), Some(true));
    /// assert_eq!(view.has_root_child("tags"), Some(true));
    /// assert_eq!(view.has_root_child("id"), Some(false));
    /// for explicit in [
    ///     serde_json::json!({"kind": "leaf"}),
    ///     serde_json::json!({"kind": "unrecorded"}),
    ///     serde_json::json!({"kind": "list", "element": {"kind": "leaf"}}),
    ///     serde_json::json!({"kind": "list-elements", "elements": []}),
    /// ] {
    ///     let row: DecodedResourceState = serde_json::from_value(serde_json::json!({
    ///         "resource_type": "test.Resource", "identity": "example", "provider": "mock",
    ///         "current": {"kind": "none"}, "explicit": explicit
    ///     })).unwrap();
    ///     assert_eq!(row.stored_explicit.view().has_root_child("name"), None);
    /// }
    /// ```
    pub fn has_root_child(&self, name: &str) -> Option<bool> {
        match &self.node {
            ExplicitFieldsViewNode::Struct { children } => Some(children.contains_key(name)),
            ExplicitFieldsViewNode::Leaf
            | ExplicitFieldsViewNode::List { .. }
            | ExplicitFieldsViewNode::ListElements { .. }
            | ExplicitFieldsViewNode::WholeList { .. }
            | ExplicitFieldsViewNode::Unrecorded => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_desired(explicit: ExplicitFields) -> Self {
        Self {
            node: ExplicitFieldsViewNode::from_desired(explicit),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExplicitFieldsViewNode {
    Leaf,
    Struct {
        children: HashMap<String, ExplicitFieldsViewNode>,
    },
    List {
        element: Box<ExplicitFieldsViewNode>,
    },
    ListElements {
        elements: Vec<ExplicitFieldsViewNode>,
    },
    WholeList {
        authored: Box<ExplicitFields>,
        pending: PendingPaths,
    },
    Unrecorded,
}

impl ExplicitFieldsViewNode {
    pub(crate) fn new(explicit: &ExplicitFields, pending: Option<&PendingRemovals>) -> Self {
        let mut view = match explicit {
            ExplicitFields::Leaf => Self::Leaf,
            ExplicitFields::Unrecorded => Self::Unrecorded,
            ExplicitFields::Struct { children } => Self::Struct {
                children: children
                    .iter()
                    .map(|(key, child)| (key.clone(), Self::new(child, None)))
                    .collect(),
            },
            ExplicitFields::List { element } => Self::List {
                element: Box::new(Self::new(element, None)),
            },
            ExplicitFields::ListElements { elements } => Self::ListElements {
                elements: elements
                    .iter()
                    .map(|element| Self::new(element, None))
                    .collect(),
            },
        };
        if let Some(pending) = pending {
            for path in pending.iter() {
                view.add_pending(path, true, false);
            }
        }
        view
    }

    // Materialize missing struct paths outside lists. Return whether a list
    // boundary accepted the path. Inside lists, prefer an authored nested list;
    // otherwise retry the containing list without guessing an element index.
    // A Leaf field with descendants may be an opaque v21 list record.
    fn add_pending(&mut self, path: &[String], field_position: bool, inside_list: bool) -> bool {
        if path.is_empty() {
            return false;
        }
        let nested_list = match self {
            Self::Struct { children } => {
                if !inside_list {
                    children.entry(path[0].clone()).or_insert_with(|| {
                        if path.len() == 1 {
                            Self::Leaf
                        } else {
                            Self::Struct {
                                children: HashMap::new(),
                            }
                        }
                    });
                }
                return children
                    .get_mut(&path[0])
                    .is_some_and(|child| child.add_pending(&path[1..], true, inside_list));
            }
            Self::List { element } => element.add_pending(path, false, true),
            Self::ListElements { elements } => elements
                .iter_mut()
                .map(|element| element.add_pending(path, false, true))
                .fold(false, |any, found| any | found),
            Self::WholeList { pending, .. } => {
                *pending = pending
                    .clone()
                    .union(PendingPaths::try_new([path.to_vec()]).expect("non-empty pending path"));
                return true;
            }
            Self::Leaf | Self::Unrecorded if !field_position => return false,
            Self::Leaf | Self::Unrecorded => false,
        };
        if nested_list {
            return true;
        }
        let stored = self.to_stored();
        let mut paths: BTreeSet<_> = stored
            .pending_removals
            .iter()
            .flat_map(|pending| pending.iter().map(<[String]>::to_vec))
            .collect();
        paths.insert(path.to_vec());
        *self = Self::WholeList {
            authored: Box::new(stored.explicit),
            pending: PendingPaths::try_new(paths).expect("non-empty pending path"),
        };
        true
    }

    fn to_stored(&self) -> StoredExplicit {
        fn split(
            view: &ExplicitFieldsViewNode,
            prefix: &mut Vec<String>,
            pending: &mut BTreeSet<Vec<String>>,
        ) -> ExplicitFields {
            match view {
                ExplicitFieldsViewNode::Leaf => ExplicitFields::Leaf,
                ExplicitFieldsViewNode::Unrecorded => ExplicitFields::Unrecorded,
                ExplicitFieldsViewNode::Struct { children } => ExplicitFields::Struct {
                    children: children
                        .iter()
                        .map(|(key, child)| {
                            prefix.push(key.clone());
                            let child = split(child, prefix, pending);
                            prefix.pop();
                            (key.clone(), child)
                        })
                        .collect(),
                },
                ExplicitFieldsViewNode::List { element } => ExplicitFields::List {
                    element: Box::new(split(element, prefix, pending)),
                },
                ExplicitFieldsViewNode::ListElements { elements } => ExplicitFields::ListElements {
                    elements: elements
                        .iter()
                        .map(|element| split(element, prefix, pending))
                        .collect(),
                },
                ExplicitFieldsViewNode::WholeList {
                    authored,
                    pending: paths,
                } => {
                    for path in paths.iter() {
                        let mut full_path = prefix.clone();
                        full_path.extend_from_slice(path);
                        pending.insert(full_path);
                    }
                    *authored.clone()
                }
            }
        }
        let mut pending = BTreeSet::new();
        let explicit = split(self, &mut Vec::new(), &mut pending);
        StoredExplicit {
            explicit,
            pending_removals: PendingRemovals::try_new(pending),
        }
    }

    pub(crate) fn from_desired(explicit: ExplicitFields) -> Self {
        Self::new(&explicit, None)
    }
}

fn merge_views(a: ExplicitFieldsViewNode, b: ExplicitFieldsViewNode) -> ExplicitFieldsViewNode {
    let a = a.to_stored();
    let b = b.to_stored();
    let pending = PendingRemovals::try_new(
        a.pending_removals
            .iter()
            .chain(b.pending_removals.iter())
            .flat_map(|pending| pending.iter().map(<[String]>::to_vec)),
    );
    ExplicitFieldsViewNode::new(&merge(a.explicit, b.explicit), pending.as_ref())
}

fn union_view_elements(
    elements: impl IntoIterator<Item = ExplicitFieldsViewNode>,
) -> ExplicitFieldsViewNode {
    elements
        .into_iter()
        .fold(ExplicitFieldsViewNode::Leaf, merge_views)
}

/// Build an `ExplicitFields::Struct` rooted at a resource's top-level
/// attributes. Lists are recorded in the resource value's order; state
/// writeback must use one of the evidence-specific stored-value builders
/// instead.
#[cfg(test)]
pub(crate) fn build_from_resource<S, D>(
    resource: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
) -> ExplicitFields {
    ExplicitFields::Struct {
        children: resource
            .attributes
            .iter()
            .map(|(k, v)| (k.clone(), build_from_value(v)))
            .collect(),
    }
}

/// Build a resource authoring tree after a read that sent no desired values.
///
/// Unmatched stored list elements remain authored (`Leaf`) because a read is
/// not evidence that the provider added them. Use
/// [`build_from_resource_for_stored_values_after_send`] only when typed send
/// evidence is available.
pub fn build_from_read_resource_for_stored_values<S, D, P: StateValueLeaf, R: ReferenceEquality>(
    resource: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
    stored_attributes: &BTreeMap<String, Value<P>>,
    schema: Option<&ResourceSchema>,
    comparison: &ComparisonContext<'_, R>,
) -> ExplicitFields {
    build_for_stored_values(
        resource,
        stored_attributes,
        schema,
        StoredValueAuthoringBasis::CarriedRead,
        comparison,
    )
}

/// Reconcile both persisted authoring records using the evidence for this write.
///
/// Accepted sent/removed attributes replace prior authoring and clear every
/// pending descendant. Creates discard the prior generation's records for all
/// attributes. Other attributes retain live removals separately from
/// their desired-backed authored tree. Imports establish desired authoring
/// without carrying any pending removals.
pub fn build_from_resource_for_stored_values<S, D, P: StateValueLeaf, R: ReferenceEquality>(
    resource: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
    prior_stored_authoring: Option<PriorStoredAuthoring<'_, P>>,
    stored_attributes: &BTreeMap<String, Value<P>>,
    basis: DesiredAuthoringBasis<'_>,
    schema: Option<&ResourceSchema>,
    comparison: &ComparisonContext<'_, R>,
) -> StoredExplicit {
    let sent_desired = match basis {
        DesiredAuthoringBasis::Sent(sent_desired) => Some(sent_desired),
        DesiredAuthoringBasis::CarriedRead => None,
        DesiredAuthoringBasis::DesiredRead => {
            return StoredExplicit::from_authored(build_from_read_resource_for_stored_values(
                resource,
                stored_attributes,
                schema,
                comparison,
            ));
        }
    };
    // A create establishes a new generation, so no prior authoring or pending
    // removal can be evidence for any of its attributes.
    let prior_stored_authoring = if sent_desired.as_ref().is_some_and(|sent| sent.is_create()) {
        None
    } else {
        prior_stored_authoring
    };
    let mut rebuilt = match prior_stored_authoring {
        Some(prior) => build_carried_from_resource_for_stored_values(
            resource,
            prior.attributes,
            prior.stored_explicit,
            stored_attributes,
            schema,
            comparison,
        ),
        None => StoredExplicit::from_authored(build_from_read_resource_for_stored_values(
            resource,
            stored_attributes,
            schema,
            comparison,
        )),
    };
    let Some(sent_desired) = sent_desired else {
        return rebuilt;
    };
    let ExplicitFields::Struct { children } = &mut rebuilt.explicit else {
        unreachable!("resource-root stored authoring is always a Struct");
    };
    let defs = schema
        .map(|schema| &schema.defs)
        .unwrap_or(empty_defs_for_schema_walks());
    for key in sent_desired.removed() {
        children.remove(key);
    }
    for (key, desired) in sent_desired.values() {
        if !sent_desired.contains(key) {
            continue;
        }
        children.insert(
            key.clone(),
            build_from_value_for_stored_value(
                desired,
                stored_attributes.get(key),
                schema
                    .and_then(|schema| schema.attributes.get(key))
                    .map(|attribute| &attribute.attr_type),
                defs,
                StoredValueAuthoringBasis::SentDesired,
                comparison,
            ),
        );
    }
    rebuilt.pending_removals = rebuilt.pending_removals.and_then(|pending| {
        PendingRemovals::try_new(
            pending
                .iter()
                .filter(|path| {
                    !sent_desired.contains(&path[0]) && !sent_desired.removed().contains(&path[0])
                })
                .map(<[String]>::to_vec),
        )
    });
    rebuilt
}

/// Build stored authoring from typed accepted-send evidence.
pub fn build_from_resource_for_stored_values_after_send<
    S,
    D,
    P: StateValueLeaf,
    R: ReferenceEquality,
>(
    resource: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
    prior_stored_authoring: Option<PriorStoredAuthoring<'_, P>>,
    stored_attributes: &BTreeMap<String, Value<P>>,
    sent_desired: &SentDesiredAttributes<'_>,
    schema: Option<&ResourceSchema>,
    comparison: &ComparisonContext<'_, R>,
) -> StoredExplicit {
    build_from_resource_for_stored_values(
        resource,
        prior_stored_authoring,
        stored_attributes,
        DesiredAuthoringBasis::Sent(sent_desired.clone()),
        schema,
        comparison,
    )
}

/// Identifies why provider values are being indexed by a fresh authoring tree.
///
/// Only a writeback directly following a sent desired value can infer that an
/// unmatched provider list element was server-added. A carried read has no
/// such evidence, so its unmatched elements start as whole-element `Leaf`
/// records; `carry_list` can then restore `Unrecorded` only from a uniquely
/// paired prior record.
#[derive(Clone, Copy)]
enum StoredValueAuthoringBasis {
    SentDesired,
    CarriedRead,
}

impl StoredValueAuthoringBasis {
    fn unmatched_list_element(self) -> ExplicitFields {
        match self {
            Self::SentDesired => ExplicitFields::Unrecorded,
            Self::CarriedRead => ExplicitFields::Leaf,
        }
    }
}

fn build_for_stored_values<S, D, P: StateValueLeaf, R: ReferenceEquality>(
    resource: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
    stored_attributes: &BTreeMap<String, Value<P>>,
    schema: Option<&ResourceSchema>,
    basis: StoredValueAuthoringBasis,
    comparison: &ComparisonContext<'_, R>,
) -> ExplicitFields {
    let defs = schema
        .map(|schema| &schema.defs)
        .unwrap_or(empty_defs_for_schema_walks());
    ExplicitFields::Struct {
        children: resource
            .attributes
            .iter()
            .map(|(key, desired)| {
                (
                    key.clone(),
                    build_from_value_for_stored_value(
                        desired,
                        stored_attributes.get(key),
                        schema
                            .and_then(|schema| schema.attributes.get(key))
                            .map(|attribute| &attribute.attr_type),
                        defs,
                        basis,
                        comparison,
                    ),
                )
            })
            .collect(),
    }
}

/// Rebuild a carried row's authoring tree against fresh provider values while
/// preserving nested removals that have not taken effect yet.
///
/// Struct children have stable key identity: prior-authored keys still in
/// config are transferred, and configured positions equal to the read are
/// adopted recursively. Unknown (`Unrecorded`) and whole-value (`Leaf`)
/// positions narrow to the configured authoring tree.
/// Per-element list authoring follows the shared stored-list pairing; removal
/// transfers require mutually unique prior/fresh and desired/fresh pairs.
/// Live removals are recorded
/// separately in `pending_removals`; list paths never include an element
/// index. Readers compare a pending list as a whole.
pub(crate) fn build_carried_from_resource_for_stored_values<
    S,
    D,
    P: StateValueLeaf,
    R: ReferenceEquality,
>(
    resource: &Resource<
        S,
        crate::resource::NoPlaceholder,
        crate::resource::AbsoluteBindingAddress,
        D,
    >,
    prior_stored_attributes: &BTreeMap<String, Value<P>>,
    prior_stored_authoring: &StoredExplicit,
    fresh_stored_attributes: &BTreeMap<String, Value<P>>,
    schema: Option<&ResourceSchema>,
    comparison: &ComparisonContext<'_, R>,
) -> StoredExplicit {
    let defs = schema
        .map(|schema| &schema.defs)
        .unwrap_or(empty_defs_for_schema_walks());
    let rebuilt = build_from_read_resource_for_stored_values(
        resource,
        fresh_stored_attributes,
        schema,
        comparison,
    );
    // Authoring metadata compares historical trees. Lift the live desired
    // shape here without admitting snapshots to desired-resource APIs.
    let prior_snapshot = prior_stored_attributes
        .iter()
        .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value)))
        .collect();
    let fresh_snapshot = fresh_stored_attributes
        .iter()
        .map(|(key, value)| (key.clone(), crate::resource::state_value_snapshot(value)))
        .collect();
    let desired_snapshot = resource
        .attributes
        .iter()
        .map(|(key, value)| (key.clone(), value.to_snapshot()))
        .collect();
    let context = CarryContext::resource(schema, defs, *comparison);
    let mut carried = match prior_stored_authoring.explicit() {
        ExplicitFields::Struct { children } => carry_struct_fields(
            children,
            rebuilt,
            Some(CarryMap::Stored(&prior_snapshot)),
            CarryMap::Index(&desired_snapshot),
            CarryMap::Stored(&fresh_snapshot),
            context,
        ),
        ExplicitFields::Leaf
        | ExplicitFields::List { .. }
        | ExplicitFields::ListElements { .. }
        | ExplicitFields::Unrecorded => CarriedNode::from(rebuilt),
    };
    // Pending removals are a record in their own right. In particular, a
    // removed top-level or struct key no longer appears in `explicit`.
    if let Some(pending) = prior_stored_authoring.pending_removals() {
        for path in pending.iter() {
            let (key, tail) = path.split_first().expect("pending paths are non-empty");
            if !desired_snapshot.contains_key(key) && context.omission_is_release(key) {
                continue;
            }
            if pending_path_is_live(
                desired_snapshot.get(key),
                fresh_snapshot.get(key),
                tail,
                context.child(key),
            ) {
                carried.pending_removals.insert(path.to_vec());
            }
        }
    }
    StoredExplicit {
        explicit: carried.explicit,
        pending_removals: PendingRemovals::try_new(carried.pending_removals),
    }
}

struct CarriedNode {
    explicit: ExplicitFields,
    pending_removals: BTreeSet<Vec<String>>,
}

impl From<ExplicitFields> for CarriedNode {
    fn from(explicit: ExplicitFields) -> Self {
        Self {
            explicit,
            pending_removals: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Copy)]
enum CarryMap<'a> {
    Stored(&'a BTreeMap<String, SnapshotValue>),
    Index(&'a IndexMap<String, SnapshotValue>),
}

impl<'a> CarryMap<'a> {
    fn get(self, key: &str) -> Option<&'a SnapshotValue> {
        match self {
            Self::Stored(fields) => fields.get(key),
            Self::Index(fields) => fields.get(key),
        }
    }
}

#[derive(Clone, Copy)]
enum CarryLocation<'a> {
    Resource(Option<&'a ResourceSchema>),
    Value(Option<&'a AttributeType>),
}

#[derive(Clone, Copy)]
struct CarryContext<'a, R: ReferenceEquality> {
    location: CarryLocation<'a>,
    defs: &'a BTreeMap<String, AttributeType>,
    comparison: ComparisonContext<'a, R>,
}

impl<'a, R: ReferenceEquality> CarryContext<'a, R> {
    fn omission_is_release(self, key: &str) -> bool {
        match self.location {
            CarryLocation::Resource(schema) => schema
                .and_then(|schema| schema.attributes.get(key))
                .is_some_and(|attribute| attribute.keyed_partial_update.is_some()),
            CarryLocation::Value(_) => false,
        }
    }

    fn resource(
        schema: Option<&'a ResourceSchema>,
        defs: &'a BTreeMap<String, AttributeType>,
        comparison: ComparisonContext<'a, R>,
    ) -> Self {
        Self {
            location: CarryLocation::Resource(schema),
            defs,
            comparison,
        }
    }

    fn value(
        attr_type: Option<&'a AttributeType>,
        defs: &'a BTreeMap<String, AttributeType>,
        comparison: ComparisonContext<'a, R>,
    ) -> Self {
        Self {
            location: CarryLocation::Value(attr_type),
            defs,
            comparison,
        }
    }

    fn child(self, key: &str) -> Self {
        let attr_type = match self.location {
            CarryLocation::Resource(schema) => schema
                .and_then(|schema| schema.attributes.get(key))
                .map(|attribute| &attribute.attr_type),
            CarryLocation::Value(attr_type) => map_entry_subtype(attr_type, key, self.defs),
        };
        Self::value(attr_type, self.defs, self.comparison)
    }

    fn list_element(self) -> Self {
        let attr_type = match self.location {
            CarryLocation::Resource(_) => None,
            CarryLocation::Value(attr_type) => list_element_type(attr_type, self.defs),
        };
        Self::value(attr_type, self.defs, self.comparison)
    }

    fn attr_type(self) -> Option<&'a AttributeType> {
        match self.location {
            CarryLocation::Resource(_) => None,
            CarryLocation::Value(attr_type) => attr_type,
        }
    }
}

fn carry_node<R: ReferenceEquality>(
    prior_explicit: &ExplicitFields,
    rebuilt: ExplicitFields,
    prior_stored: Option<&SnapshotValue>,
    desired: &SnapshotValue,
    fresh: &SnapshotValue,
    context: CarryContext<'_, R>,
) -> CarriedNode {
    match prior_explicit {
        // A prior Leaf authors every configured descendant, so its
        // intersection with config is the rebuilt config tree.
        ExplicitFields::Leaf | ExplicitFields::Unrecorded => CarriedNode::from(rebuilt),
        ExplicitFields::List { .. } => {
            carry_legacy_list(prior_explicit, rebuilt, desired, fresh, context)
        }
        ExplicitFields::Struct { .. } => carry_struct(
            prior_explicit,
            rebuilt,
            prior_stored,
            desired,
            fresh,
            context,
        ),
        ExplicitFields::ListElements { elements } => {
            carry_list(elements, rebuilt, prior_stored, desired, fresh, context)
        }
    }
}

/// Intersect positions with stable field identity. Stored-index list records
/// must go through `carry_list` with value-pairing evidence, never an index zip
/// or a union of different prior elements. A legacy list has one shared record
/// that applies to every element instead.
fn intersect_carried_authoring(prior: &ExplicitFields, rebuilt: ExplicitFields) -> ExplicitFields {
    match (prior, rebuilt) {
        (ExplicitFields::Leaf, rebuilt) => rebuilt,
        (ExplicitFields::Struct { children: prior }, ExplicitFields::Struct { children }) => {
            ExplicitFields::Struct {
                children: children
                    .into_iter()
                    .filter_map(|(key, child)| {
                        prior.get(&key).map(|prior_child| {
                            (key, intersect_carried_authoring(prior_child, child))
                        })
                    })
                    .collect(),
            }
        }
        (ExplicitFields::List { element }, ExplicitFields::ListElements { elements }) => {
            ExplicitFields::ListElements {
                elements: elements
                    .into_iter()
                    .map(|child| intersect_carried_authoring(element, child))
                    .collect(),
            }
        }
        (ExplicitFields::List { element: prior }, ExplicitFields::List { element }) => {
            ExplicitFields::List {
                element: Box::new(intersect_carried_authoring(prior, *element)),
            }
        }
        (_, rebuilt) => rebuilt,
    }
}

fn carry_legacy_list<R: ReferenceEquality>(
    prior_explicit: &ExplicitFields,
    rebuilt: ExplicitFields,
    desired: &SnapshotValue,
    fresh: &SnapshotValue,
    context: CarryContext<'_, R>,
) -> CarriedNode {
    let ExplicitFields::List { element } = prior_explicit else {
        unreachable!("legacy list authoring required");
    };
    let (Some(desired_items), Some(fresh_items)) = (concrete_list(desired), concrete_list(fresh))
    else {
        return CarriedNode::from(intersect_carried_authoring(prior_explicit, rebuilt));
    };
    let rebuilt = match rebuilt {
        ExplicitFields::ListElements { elements } => {
            let mut carried_elements = elements
                .iter()
                .cloned()
                .map(|child| intersect_carried_authoring(element, child))
                .collect::<Vec<_>>();
            let item_context = context.list_element();
            for (desired_index, fresh_index) in pair_list_elements(
                desired_items,
                fresh_items,
                item_context.attr_type(),
                context.defs,
                &context.comparison,
            )
            .into_iter()
            .enumerate()
            {
                if let Some(fresh_index) = fresh_index {
                    let paths = context.comparison.index_paths(fresh_index, desired_index);
                    carried_elements[fresh_index] = carry_node(
                        element,
                        elements[fresh_index].clone(),
                        None,
                        &desired_items[desired_index],
                        &fresh_items[fresh_index],
                        CarryContext {
                            comparison: context.comparison.at_paths(&paths),
                            ..item_context
                        },
                    )
                    .explicit;
                }
            }
            ExplicitFields::ListElements {
                elements: carried_elements,
            }
        }
        other => intersect_carried_authoring(prior_explicit, other),
    };
    let (pending_by_element, _) = pending_paths_by_element(
        std::slice::from_ref(element),
        desired_items,
        fresh_items,
        context.list_element(),
    );
    CarriedNode {
        explicit: rebuilt,
        pending_removals: pending_by_element.into_iter().flatten().collect(),
    }
}

fn carry_struct<R: ReferenceEquality>(
    prior_explicit: &ExplicitFields,
    rebuilt: ExplicitFields,
    prior_stored: Option<&SnapshotValue>,
    desired: &SnapshotValue,
    fresh: &SnapshotValue,
    context: CarryContext<'_, R>,
) -> CarriedNode {
    let ExplicitFields::Struct {
        children: prior_children,
    } = prior_explicit
    else {
        unreachable!("struct authoring required");
    };
    let (Some(desired_fields), Some(fresh_fields)) = (concrete_map(desired), concrete_map(fresh))
    else {
        return CarriedNode::from(intersect_carried_authoring(prior_explicit, rebuilt));
    };
    carry_struct_fields(
        prior_children,
        rebuilt,
        prior_stored.and_then(concrete_map).map(CarryMap::Index),
        CarryMap::Index(desired_fields),
        CarryMap::Index(fresh_fields),
        context,
    )
}

fn carry_struct_fields<R: ReferenceEquality>(
    prior_children: &HashMap<String, ExplicitFields>,
    rebuilt: ExplicitFields,
    prior_fields: Option<CarryMap<'_>>,
    desired_fields: CarryMap<'_>,
    fresh_fields: CarryMap<'_>,
    context: CarryContext<'_, R>,
) -> CarriedNode {
    let mut rebuilt_children = match rebuilt {
        ExplicitFields::Struct { children } => children,
        other @ (ExplicitFields::Leaf
        | ExplicitFields::List { .. }
        | ExplicitFields::ListElements { .. }
        | ExplicitFields::Unrecorded) => {
            return CarriedNode {
                explicit: other,
                pending_removals: BTreeSet::new(),
            };
        }
    };
    // Prior authoring survives intersected with config. New configured keys
    // require equality at each position; an absent or differing read cannot
    // establish that an unapplied addition was authored.
    rebuilt_children.retain(|key, child| {
        if prior_children.contains_key(key) {
            return true;
        }
        let (Some(desired), Some(fresh)) = (desired_fields.get(key), fresh_fields.get(key)) else {
            return false;
        };
        let paths = context
            .comparison
            .entry_paths(key, context.attr_type(), context.defs);
        let Some(adopted) = adopt_equal_carried_authoring(
            desired,
            fresh,
            CarryContext {
                comparison: context.comparison.at_paths(&paths),
                ..context.child(key)
            },
        ) else {
            return false;
        };
        *child = adopted;
        true
    });
    let mut pending_removals = BTreeSet::new();

    #[allow(clippy::iter_over_hash_type)] // order reaches output; migration tracked in #4414
    for (key, prior_child) in prior_children {
        match (desired_fields.get(key), fresh_fields.get(key)) {
            (Some(desired_child), fresh_child) => {
                let Some(rebuilt_child) = rebuilt_children.remove(key) else {
                    continue;
                };
                let paths = context
                    .comparison
                    .entry_paths(key, context.attr_type(), context.defs);
                let carried = match fresh_child {
                    Some(fresh_child) => carry_node(
                        prior_child,
                        rebuilt_child,
                        prior_fields.and_then(|fields| fields.get(key)),
                        desired_child,
                        fresh_child,
                        CarryContext {
                            comparison: context.comparison.at_paths(&paths),
                            ..context.child(key)
                        },
                    ),
                    None => {
                        CarriedNode::from(intersect_carried_authoring(prior_child, rebuilt_child))
                    }
                };
                pending_removals.extend(
                    carried
                        .pending_removals
                        .into_iter()
                        .map(|path| std::iter::once(key.clone()).chain(path).collect()),
                );
                rebuilt_children.insert(key.clone(), carried.explicit);
            }
            (None, Some(_)) if !context.omission_is_release(key) => {
                pending_removals.insert(vec![key.clone()]);
            }
            (None, _) => {}
        }
    }

    CarriedNode {
        explicit: ExplicitFields::Struct {
            children: rebuilt_children,
        },
        pending_removals,
    }
}

/// Adopt configured positions with read evidence, retaining stored list indices
/// only when the shared pairing establishes an equal configured element.
fn adopt_equal_carried_authoring<R: ReferenceEquality>(
    desired: &SnapshotValue,
    fresh: &SnapshotValue,
    context: CarryContext<'_, R>,
) -> Option<ExplicitFields> {
    match (desired, fresh) {
        (
            Value::Concrete(ConcreteValue::Map(desired_fields)),
            Value::Concrete(ConcreteValue::Map(fresh_fields)),
        ) => {
            let children: HashMap<_, _> = desired_fields
                .iter()
                .filter_map(|(key, desired)| {
                    let paths =
                        context
                            .comparison
                            .entry_paths(key, context.attr_type(), context.defs);
                    adopt_equal_carried_authoring(
                        desired,
                        fresh_fields.get(key)?,
                        CarryContext {
                            comparison: context.comparison.at_paths(&paths),
                            ..context.child(key)
                        },
                    )
                    .map(|child| (key.clone(), child))
                })
                .collect();
            (!children.is_empty()
                || (desired_fields.is_empty() && carried_values_equal(desired, fresh, context)))
            .then_some(ExplicitFields::Struct { children })
        }
        (
            Value::Concrete(ConcreteValue::List(desired_items)),
            Value::Concrete(ConcreteValue::List(fresh_items)),
        ) => {
            let item_context = context.list_element();
            let mut elements = vec![ExplicitFields::Unrecorded; fresh_items.len()];
            let mut adopted = desired_items.is_empty() && fresh_items.is_empty();
            for (desired_index, fresh_index) in pair_list_elements(
                desired_items,
                fresh_items,
                item_context.attr_type(),
                context.defs,
                &context.comparison.swapped(),
            )
            .into_iter()
            .enumerate()
            {
                let Some(fresh_index) = fresh_index else {
                    continue;
                };
                let paths = context.comparison.index_paths(fresh_index, desired_index);
                let comparison = context.comparison.at_paths(&paths);
                if carried_values_equal(
                    &desired_items[desired_index],
                    &fresh_items[fresh_index],
                    CarryContext {
                        comparison,
                        ..item_context
                    },
                ) {
                    elements[fresh_index] = build_from_value_for_stored_value(
                        &desired_items[desired_index],
                        Some(&fresh_items[fresh_index]),
                        item_context.attr_type(),
                        context.defs,
                        StoredValueAuthoringBasis::CarriedRead,
                        &comparison,
                    );
                    adopted = true;
                }
            }
            adopted.then_some(ExplicitFields::ListElements { elements })
        }
        _ => carried_values_equal(desired, fresh, context).then_some(ExplicitFields::Leaf),
    }
}

fn carried_values_equal<R: ReferenceEquality>(
    desired: &SnapshotValue,
    fresh: &SnapshotValue,
    context: CarryContext<'_, R>,
) -> bool {
    // Historical placeholders and deferred expressions grant no new authoring,
    // even when their stored representation happens to compare equal.
    desired
        .to_value_at("authoring")
        .is_ok_and(|value| crate::resource::knowledge::is_known_public(&value))
        && crate::differ::type_aware_equal(
            fresh,
            desired,
            context.attr_type(),
            context.defs,
            &context.comparison,
        )
}

fn carry_list<R: ReferenceEquality>(
    prior_elements: &[ExplicitFields],
    rebuilt: ExplicitFields,
    prior_stored: Option<&SnapshotValue>,
    desired: &SnapshotValue,
    fresh: &SnapshotValue,
    context: CarryContext<'_, R>,
) -> CarriedNode {
    let (Some(desired_items), Some(fresh_items)) = (concrete_list(desired), concrete_list(fresh))
    else {
        return CarriedNode {
            explicit: rebuilt,
            pending_removals: BTreeSet::new(),
        };
    };
    // Compute nested-removal candidates and their desired/fresh identity
    // evidence. Whole-element removals still require the pairing below even
    // when there are no nested field paths.
    let item_context = context.list_element();
    let (candidate_paths, mut desired_by_fresh) =
        pending_paths_by_element(prior_elements, desired_items, fresh_items, item_context);
    let has_pending_paths = candidate_paths.iter().any(|paths| !paths.is_empty());

    let item_type = item_context.attr_type();
    let fresh_to_desired = pair_list_elements_with_uniqueness(
        fresh_items,
        desired_items,
        item_type,
        context.defs,
        &context.comparison,
    );
    let has_unmatched_fresh = fresh_to_desired
        .iter()
        .any(|pairing| matches!(pairing, ListElementPairing::Unmatched));
    let Some(prior_items) = prior_stored.and_then(concrete_list) else {
        return carried_list_without_alignment(
            &candidate_paths,
            rebuilt,
            has_pending_paths,
            has_unmatched_fresh,
        );
    };
    if prior_elements.len() != prior_items.len() {
        return carried_list_without_alignment(
            &candidate_paths,
            rebuilt,
            has_pending_paths,
            has_unmatched_fresh,
        );
    }

    // `pending_paths_by_element` skips identity work when there are no nested
    // field removals. Whole-element removals still need that evidence so their
    // prior authored record survives a carried refresh.
    if desired_by_fresh.len() != fresh_items.len() {
        desired_by_fresh = mutually_unique_pairs(
            fresh_items,
            desired_items,
            item_type,
            context.defs,
            &context.comparison,
        );
    }

    let prior_to_desired = pair_list_elements_with_uniqueness(
        prior_items,
        desired_items,
        item_type,
        context.defs,
        &context.comparison,
    );
    let prior_to_fresh = mutually_unique_pairs(
        prior_items,
        fresh_items,
        item_type,
        context.defs,
        &context.comparison,
    );
    if has_unmatched_fresh
        && prior_to_fresh.iter().any(Option::is_none)
        && item_type.is_some_and(|ty| type_contains_reference(ty, context.defs, 0))
    {
        // Saved plans and newly returned references may have no prepared
        // identity evidence. Byte inequality cannot establish a new element
        // or discard its prior field provenance. Keep the authored field union
        // until identity can be established; never promote provider defaults
        // to whole-element Leaf authoring merely because alias bytes changed.
        let prior = ExplicitFields::List {
            element: Box::new(union_elements(prior_elements.iter().cloned())),
        };
        return carried_list_without_alignment(
            &candidate_paths,
            if has_pending_paths {
                rebuilt
            } else {
                merge(prior, build_legacy_list(desired_items))
            },
            has_pending_paths,
            has_unmatched_fresh,
        );
    }
    // The normal builder deliberately retains only the stable stored-index
    // authoring vector (including deterministic choices for duplicates). It
    // does not retain the desired index or uniqueness evidence, so transfer
    // must ask the shared pairing engine for that evidence here rather than
    // reverse-engineering identity from equal-looking authoring subtrees.
    let mut rebuilt_elements = match rebuilt {
        ExplicitFields::ListElements { elements } => elements,
        other @ (ExplicitFields::Leaf
        | ExplicitFields::Struct { .. }
        | ExplicitFields::List { .. }
        | ExplicitFields::Unrecorded) => {
            return CarriedNode {
                explicit: other,
                pending_removals: BTreeSet::new(),
            };
        }
    };
    // Authoring uses #3946's deterministic pairing even for duplicate peers.
    // Uniqueness remains necessary for transferring pending removals below.
    let paired_prior_to_fresh = pair_list_elements(
        prior_items,
        fresh_items,
        item_type,
        context.defs,
        &context.comparison,
    );
    let mut authored_desired_by_fresh = vec![None; fresh_items.len()];
    for (desired_index, fresh_index) in pair_list_elements(
        desired_items,
        fresh_items,
        item_type,
        context.defs,
        &context.comparison,
    )
    .into_iter()
    .enumerate()
    {
        if let Some(fresh_index) = fresh_index {
            authored_desired_by_fresh[fresh_index] = Some(desired_index);
        }
    }
    let mut prior_by_fresh = vec![None; fresh_items.len()];
    for (prior_index, fresh_index) in paired_prior_to_fresh.iter().enumerate() {
        if let Some(fresh_index) = fresh_index {
            prior_by_fresh[*fresh_index] = Some(&prior_elements[prior_index]);
        }
    }
    for (fresh_index, desired_index) in authored_desired_by_fresh.iter().enumerate() {
        let Some(desired_index) = *desired_index else {
            continue;
        };
        if prior_by_fresh[fresh_index]
            .is_none_or(|prior| matches!(prior, ExplicitFields::Unrecorded))
        {
            let paths = context.comparison.index_paths(fresh_index, desired_index);
            if !carried_values_equal(
                &desired_items[desired_index],
                &fresh_items[fresh_index],
                CarryContext {
                    comparison: context.comparison.at_paths(&paths),
                    ..item_context
                },
            ) {
                rebuilt_elements[fresh_index] = ExplicitFields::Unrecorded;
            }
        }
    }
    // Pending removals use the same carried intersection for paired elements.
    // Keep the existing fallback for unmatched whole-element removals.
    let mut rebuilt_authored_elements = rebuilt_elements.clone();
    let mut pending_removals = BTreeSet::new();
    let mut unresolved_pending = BTreeSet::new();

    for (prior_index, prior_element) in prior_elements.iter().enumerate() {
        let uniquely_aligned = prior_to_fresh[prior_index].and_then(|fresh_index| {
            desired_by_fresh[fresh_index].map(|desired_index| (desired_index, fresh_index))
        });
        if let Some((desired_index, fresh_index)) = uniquely_aligned {
            let paths = context.comparison.index_paths(fresh_index, desired_index);
            let carried = carry_node(
                prior_element,
                rebuilt_elements[fresh_index].clone(),
                Some(&prior_items[prior_index]),
                &desired_items[desired_index],
                &fresh_items[fresh_index],
                CarryContext {
                    comparison: context.comparison.at_paths(&paths),
                    ..item_context
                },
            );
            // Intersect with this paired prior element and adopt equal new
            // fields. Unknown elements require equality before seeding above.
            pending_removals.extend(carried.pending_removals);
            rebuilt_authored_elements[fresh_index] = carried.explicit.clone();
            rebuilt_elements[fresh_index] = carried.explicit;
        } else if let Some(fresh_index) = prior_to_fresh[prior_index]
            && matches!(
                fresh_to_desired.get(fresh_index),
                Some(ListElementPairing::Unmatched)
            )
        {
            // A previously authored whole element is still present after the
            // desired list removed it. Preserve its prior authoring record so
            // element-aware projection cannot mistake the failed removal for
            // a provider-added element. An Unrecorded prior element remains
            // Unrecorded, so genuine server additions stay suppressible.
            rebuilt_elements[fresh_index] = prior_element.clone();
        } else if matches!(
            prior_to_desired.get(prior_index),
            Some(ListElementPairing::Unique(_) | ListElementPairing::Ambiguous)
        ) {
            unresolved_pending.extend(candidate_paths[prior_index].iter().cloned());
        }
        if uniquely_aligned.is_none()
            && let Some(fresh_index) = paired_prior_to_fresh[prior_index]
            && let Some(desired_index) = authored_desired_by_fresh[fresh_index]
        {
            let paths = context.comparison.index_paths(fresh_index, desired_index);
            let carried = carry_node(
                prior_element,
                rebuilt_elements[fresh_index].clone(),
                Some(&prior_items[prior_index]),
                &desired_items[desired_index],
                &fresh_items[fresh_index],
                CarryContext {
                    comparison: context.comparison.at_paths(&paths),
                    ..item_context
                },
            );
            // A deterministic pairing establishes which prior authoring to
            // intersect, but contributes no new pending-removal evidence.
            rebuilt_authored_elements[fresh_index] = carried.explicit.clone();
            rebuilt_elements[fresh_index] = carried.explicit;
        }
    }

    pending_removals.extend(unresolved_pending);
    if !pending_removals.is_empty() {
        return CarriedNode {
            explicit: ExplicitFields::ListElements {
                elements: rebuilt_authored_elements,
            },
            pending_removals,
        };
    }

    CarriedNode {
        explicit: ExplicitFields::ListElements {
            elements: rebuilt_elements,
        },
        pending_removals,
    }
}

fn type_contains_reference(
    ty: &AttributeType,
    defs: &BTreeMap<String, AttributeType>,
    depth: usize,
) -> bool {
    if depth >= 64 {
        return true;
    }
    use crate::schema::AttrTypeKind;
    match &ty.kind {
        AttrTypeKind::Reference { .. } => true,
        AttrTypeKind::Ref(name) => defs
            .get(name)
            .is_some_and(|ty| type_contains_reference(ty, defs, depth + 1)),
        AttrTypeKind::List { element_type, .. } => {
            type_contains_reference(element_type, defs, depth + 1)
        }
        AttrTypeKind::Map { value, .. } => type_contains_reference(value, defs, depth + 1),
        AttrTypeKind::Struct { fields, .. } => fields
            .iter()
            .any(|field| type_contains_reference(&field.field_type, defs, depth + 1)),
        AttrTypeKind::Union(_) => {
            crate::schema::union_members_with_defs(ty, defs).is_some_and(|members| {
                members.any_on_path(&mut Vec::new(), |member, _| {
                    type_contains_reference(member.as_attr(), defs, depth + 1)
                })
            })
        }
        _ => false,
    }
}

fn carried_list_without_alignment(
    candidate_paths: &[BTreeSet<Vec<String>>],
    rebuilt: ExplicitFields,
    has_pending_paths: bool,
    has_unmatched_fresh: bool,
) -> CarriedNode {
    if has_pending_paths {
        let pending = candidate_paths
            .iter()
            .flat_map(|paths| paths.iter().cloned())
            .collect::<BTreeSet<_>>();
        CarriedNode {
            explicit: rebuilt,
            pending_removals: pending,
        }
    } else if has_unmatched_fresh {
        // Without the prior stored list, an unmatched fresh element could be
        // either a provider addition or a still-live authored removal. Lose
        // element identity deliberately so legacy projection keeps it visible.
        CarriedNode {
            explicit: demote_list_elements_to_union(&rebuilt),
            pending_removals: BTreeSet::new(),
        }
    } else {
        CarriedNode {
            explicit: rebuilt,
            pending_removals: BTreeSet::new(),
        }
    }
}

fn mutually_unique_pairs<R: ReferenceEquality>(
    left: &[SnapshotValue],
    right: &[SnapshotValue],
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    comparison: &ComparisonContext<'_, R>,
) -> Vec<Option<usize>> {
    let forward = pair_list_elements_with_uniqueness(left, right, attr_type, defs, comparison);
    let reverse = pair_list_elements_with_uniqueness(right, left, attr_type, defs, comparison);
    forward
        .into_iter()
        .enumerate()
        .map(|(left_index, pairing)| match pairing {
            ListElementPairing::Unique(right_index) => match reverse.get(right_index) {
                Some(ListElementPairing::Unique(reverse_index)) if *reverse_index == left_index => {
                    Some(right_index)
                }
                Some(ListElementPairing::Unique(_))
                | Some(ListElementPairing::Ambiguous)
                | Some(ListElementPairing::Unmatched)
                | None => None,
            },
            ListElementPairing::Ambiguous | ListElementPairing::Unmatched => None,
        })
        .collect()
}

fn pending_paths_by_element<R: ReferenceEquality>(
    elements: &[ExplicitFields],
    desired_items: &[SnapshotValue],
    fresh_items: &[SnapshotValue],
    item_context: CarryContext<'_, R>,
) -> (Vec<BTreeSet<Vec<String>>>, Vec<Option<usize>>) {
    let authored_by_element: Vec<_> = elements
        .iter()
        .map(|element| {
            let mut paths = BTreeSet::new();
            collect_authored_paths(element, &mut Vec::new(), &mut paths);
            paths
        })
        .collect();
    let mut authored_counts = BTreeMap::new();
    for path in authored_by_element.iter().flatten() {
        *authored_counts.entry(path.clone()).or_insert(0) += 1;
    }
    let (candidates, desired_by_fresh) =
        pending_candidate_paths(authored_counts, desired_items, fresh_items, item_context);

    (
        authored_by_element
            .into_iter()
            .map(|paths| paths.intersection(&candidates).cloned().collect())
            .collect(),
        desired_by_fresh,
    )
}

fn pending_candidate_paths<R: ReferenceEquality>(
    prior_authored_counts: BTreeMap<Vec<String>, usize>,
    desired_items: &[SnapshotValue],
    fresh_items: &[SnapshotValue],
    item_context: CarryContext<'_, R>,
) -> (BTreeSet<Vec<String>>, Vec<Option<usize>>) {
    let broad_candidates: BTreeSet<_> = prior_authored_counts
        .into_iter()
        .filter_map(|(path, prior_authored_count)| {
            let desired_authored_count = desired_items
                .iter()
                .filter(|item| field_path_is_present(item, &path))
                .count();
            let some_fresh_item_has_path = fresh_items
                .iter()
                .any(|item| field_path_is_present(item, &path));
            (prior_authored_count > desired_authored_count && some_fresh_item_has_path)
                .then_some(path)
        })
        .collect();

    if broad_candidates.is_empty() {
        return (BTreeSet::new(), Vec::new());
    }

    let desired_by_fresh = mutually_unique_pairs(
        fresh_items,
        desired_items,
        item_context.attr_type(),
        item_context.defs,
        &item_context.comparison,
    );
    let pending = broad_candidates
        .into_iter()
        .filter(|path| {
            fresh_items
                .iter()
                .enumerate()
                .filter(|(_, fresh_item)| field_path_is_present(fresh_item, path))
                .any(|(fresh_index, _)| {
                    desired_by_fresh[fresh_index].is_none_or(|desired_index| {
                        !field_path_is_present(&desired_items[desired_index], path)
                    })
                })
        })
        .collect::<BTreeSet<_>>();

    // With count evidence for an authored removal, identity uncertainty
    // resolves toward a visible retry. Indistinguishable duplicate identities
    // and reorder plus mutation can still require WholeList because guessing
    // an element could silently drop a removal. A zero-similarity replacement
    // is Unmatched instead: its whole-element change is already visible to the
    // normal list diff as a removal/addition.
    //
    // Known boundary: removing P from one ambiguous element while adding P to
    // another in the same failed update leaves the authored counts equal, so
    // this deliberately does not infer a pending removal.
    (pending, desired_by_fresh)
}

fn pending_path_is_live<R: ReferenceEquality>(
    desired: Option<&SnapshotValue>,
    fresh: Option<&SnapshotValue>,
    path: &[String],
    context: CarryContext<'_, R>,
) -> bool {
    let Some(fresh) = fresh else {
        return false;
    };
    if !field_path_is_present(fresh, path) {
        return false;
    }
    let Some(desired) = desired else {
        return true;
    };
    let desired_is_known = || {
        desired.to_value_at("authoring").is_ok_and(|value| {
            value
                .knowledge(&KnowledgeContext::validation())
                .is_ok_and(|proof| matches!(proof.into_classification(), Classification::Known(_)))
        })
    };
    let Some((key, tail)) = path.split_first() else {
        // Only a known value reauthors this exact position.
        return !desired_is_known();
    };
    if let (Some(desired_fields), Some(fresh_fields)) = (concrete_map(desired), concrete_map(fresh))
    {
        return pending_path_is_live(
            desired_fields.get(key),
            fresh_fields.get(key),
            tail,
            context.child(key),
        );
    }
    // Unknown config grants no reauthoring evidence. In particular, a list
    // with pending elements cannot prove the occurrence counts below yet.
    if !desired_is_known() {
        return true;
    }
    if let (Some(desired_items), Some(fresh_items)) = (concrete_list(desired), concrete_list(fresh))
    {
        let item_context = context.list_element();
        // An index-free path has no element identity. Reuse the same
        // occurrence counts and mutual pairing as newly detected removals.
        let live_count = fresh_items
            .iter()
            .filter(|item| field_path_is_present(item, path))
            .count();
        let (pending, _) = pending_candidate_paths(
            BTreeMap::from([(path.to_vec(), live_count)]),
            desired_items,
            fresh_items,
            item_context,
        );
        if !pending.is_empty() {
            return true;
        }
        // A nested list can still have pending removals even when every
        // outer element contains the path. Descend only through proven pairs.
        let desired_by_fresh = mutually_unique_pairs(
            fresh_items,
            desired_items,
            item_context.attr_type(),
            context.defs,
            &context.comparison,
        );
        return fresh_items.iter().enumerate().any(|(index, item)| {
            path_crosses_list(item, path)
                && desired_by_fresh[index].is_some_and(|desired_index| {
                    pending_path_is_live(
                        Some(&desired_items[desired_index]),
                        Some(item),
                        path,
                        item_context,
                    )
                })
        });
    }
    // An authored opaque/scalar ancestor covers the pending descendant.
    false
}

fn path_crosses_list(value: &SnapshotValue, path: &[String]) -> bool {
    let Some((key, tail)) = path.split_first() else {
        return false;
    };
    if concrete_list(value).is_some() {
        return true;
    }
    concrete_map(value)
        .and_then(|fields| fields.get(key))
        .is_some_and(|child| path_crosses_list(child, tail))
}

fn collect_authored_paths(
    explicit: &ExplicitFields,
    prefix: &mut Vec<String>,
    paths: &mut BTreeSet<Vec<String>>,
) {
    match explicit {
        ExplicitFields::Leaf => {
            if !prefix.is_empty() {
                paths.insert(prefix.clone());
            }
        }
        ExplicitFields::Struct { children } => {
            let before = paths.len();
            #[allow(clippy::iter_over_hash_type)]
            // keyed rebuild: authored paths accumulate in a BTreeSet without comparison callbacks
            for (key, child) in children {
                if matches!(child, ExplicitFields::Unrecorded) {
                    continue;
                }
                prefix.push(key.clone());
                collect_authored_paths(child, prefix, paths);
                prefix.pop();
            }
            if paths.len() == before && children.is_empty() && !prefix.is_empty() {
                paths.insert(prefix.clone());
            }
        }
        ExplicitFields::List { element } => {
            let before = paths.len();
            collect_authored_paths(element, prefix, paths);
            if paths.len() == before && !prefix.is_empty() {
                paths.insert(prefix.clone());
            }
        }
        ExplicitFields::ListElements { elements } => {
            let before = paths.len();
            for element in elements {
                collect_authored_paths(element, prefix, paths);
            }
            if paths.len() == before && !prefix.is_empty() {
                paths.insert(prefix.clone());
            }
        }
        ExplicitFields::Unrecorded => {}
    }
}

fn field_path_is_present(value: &SnapshotValue, path: &[String]) -> bool {
    let Some((head, tail)) = path.split_first() else {
        return true;
    };
    match value {
        Value::Concrete(ConcreteValue::Map(fields)) => fields
            .get(head)
            .is_some_and(|child| field_path_is_present(child, tail)),
        Value::Concrete(ConcreteValue::List(items)) => {
            items.iter().any(|item| field_path_is_present(item, path))
        }
        Value::Concrete(
            ConcreteValue::String(_)
            | ConcreteValue::EnumIdentifier(_)
            | ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_),
        )
        | Value::Deferred(_) => false,
        crate::resource::Value::Reference(never) | crate::resource::Value::Conversion(never) => {
            match *never {}
        }
    }
}

fn concrete_map(value: &SnapshotValue) -> Option<&IndexMap<String, SnapshotValue>> {
    if let Value::Concrete(ConcreteValue::Map(fields)) = value {
        Some(fields)
    } else {
        None
    }
}

fn concrete_list(value: &SnapshotValue) -> Option<&[SnapshotValue]> {
    if let Value::Concrete(ConcreteValue::List(items)) = value {
        Some(items)
    } else {
        None
    }
}

/// Build an `ExplicitFields` tree describing the structural shape of a
/// `Value`. `Value::Concrete(ConcreteValue::Map)` is treated as a struct (each key becomes a
/// struct child); every `Value::Concrete(ConcreteValue::List)` becomes `ListElements` in the
/// value's own order; everything else is a `Leaf`.
pub fn build_from_value(value: &Value) -> ExplicitFields {
    match value {
        Value::Concrete(ConcreteValue::Map(fields)) => ExplicitFields::Struct {
            children: fields
                .iter()
                .map(|(k, v)| (k.clone(), build_from_value(v)))
                .collect(),
        },
        Value::Concrete(ConcreteValue::List(items)) => ExplicitFields::ListElements {
            elements: items.iter().map(build_from_value).collect(),
        },
        _ => ExplicitFields::Leaf,
    }
}

// State-writeback shape metadata may contain historical hash leaves. These
// walkers inspect containers and compare snapshots; they never evaluate them.
fn build_from_value_for_stored_value<P: StateValueLeaf, Q: StateValueLeaf, R: ReferenceEquality>(
    desired: &Value<P>,
    stored: Option<&Value<Q>>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    basis: StoredValueAuthoringBasis,
    comparison: &ComparisonContext<'_, R>,
) -> ExplicitFields {
    match desired {
        Value::Concrete(ConcreteValue::Map(desired_fields)) => {
            let stored_fields = match stored {
                Some(Value::Concrete(ConcreteValue::Map(fields))) => Some(fields),
                _ => None,
            };
            ExplicitFields::Struct {
                children: desired_fields
                    .iter()
                    .map(|(key, desired_child)| {
                        (
                            key.clone(),
                            build_from_value_for_stored_value(
                                desired_child,
                                stored_fields.and_then(|fields| fields.get(key)),
                                map_entry_subtype(attr_type, key, defs),
                                defs,
                                basis,
                                comparison,
                            ),
                        )
                    })
                    .collect(),
            }
        }
        Value::Concrete(ConcreteValue::List(desired_items)) => match stored {
            Some(Value::Concrete(ConcreteValue::List(stored_items))) => {
                let item_type = list_element_type(attr_type, defs);
                let pairings =
                    pair_list_elements(desired_items, stored_items, item_type, defs, comparison);
                if matches!(basis, StoredValueAuthoringBasis::SentDesired)
                    && pairings.iter().any(Option::is_none)
                {
                    // If any sent element cannot be found in the read-back,
                    // the pairing is not trustworthy enough to classify the
                    // remaining stored elements as server-added. Preserve the
                    // legacy union so all stored elements stay visible.
                    return build_legacy_list(desired_items);
                }
                let mut elements = vec![basis.unmatched_list_element(); stored_items.len()];
                for (desired_index, stored_index) in pairings.into_iter().enumerate() {
                    if let Some(stored_index) = stored_index {
                        elements[stored_index] = build_from_value_for_stored_value(
                            &desired_items[desired_index],
                            Some(&stored_items[stored_index]),
                            item_type,
                            defs,
                            basis,
                            comparison,
                        );
                    }
                }
                ExplicitFields::ListElements { elements }
            }
            _ => build_legacy_list(desired_items),
        },
        _ => ExplicitFields::Leaf,
    }
}

fn build_legacy_list<P: StateValueLeaf>(items: &[Value<P>]) -> ExplicitFields {
    ExplicitFields::List {
        element: Box::new(
            items
                .iter()
                .map(build_from_value_conservatively)
                .fold(ExplicitFields::Leaf, merge),
        ),
    }
}

fn build_from_value_conservatively<P: StateValueLeaf>(value: &Value<P>) -> ExplicitFields {
    match value {
        Value::Concrete(ConcreteValue::Map(fields)) => ExplicitFields::Struct {
            children: fields
                .iter()
                .map(|(key, value)| (key.clone(), build_from_value_conservatively(value)))
                .collect(),
        },
        Value::Concrete(ConcreteValue::List(items)) => build_legacy_list(items),
        _ => ExplicitFields::Leaf,
    }
}

fn union_elements(elements: impl IntoIterator<Item = ExplicitFields>) -> ExplicitFields {
    elements.into_iter().fold(ExplicitFields::Leaf, merge)
}

/// Conservatively discard every stored-index-aligned list vector in an authoring tree.
///
/// This is used when a fresh provider read replaces stored values but no desired values exist to
/// realign their authoring records. Each vector becomes its legacy union restriction, including
/// vectors nested inside structs and lists.
pub fn demote_list_elements_to_union(explicit: &ExplicitFields) -> ExplicitFields {
    match explicit {
        ExplicitFields::Leaf => ExplicitFields::Leaf,
        ExplicitFields::Unrecorded => ExplicitFields::Unrecorded,
        ExplicitFields::Struct { children } => ExplicitFields::Struct {
            children: children
                .iter()
                .map(|(key, child)| (key.clone(), demote_list_elements_to_union(child)))
                .collect(),
        },
        ExplicitFields::List { element } => ExplicitFields::List {
            element: Box::new(demote_list_elements_to_union(element)),
        },
        ExplicitFields::ListElements { elements } => ExplicitFields::List {
            element: Box::new(union_elements(
                elements.iter().map(demote_list_elements_to_union),
            )),
        },
    }
}

/// Combine two `ExplicitFields` trees by union semantics.
///
/// A root `ListElements` operand is always reduced to a legacy `List` union before it crosses this
/// seam, so this function never returns `ListElements` at the root. An unmatched nested struct
/// child can retain its existing shape; merge results are transient and are never persisted as row
/// authoring.
pub fn merge(a: ExplicitFields, b: ExplicitFields) -> ExplicitFields {
    use ExplicitFields::*;
    match (a, b) {
        (ListElements { elements: a }, ListElements { elements: b }) => List {
            element: Box::new(merge(union_elements(a), union_elements(b))),
        },
        (ListElements { elements }, List { element })
        | (List { element }, ListElements { elements }) => List {
            element: Box::new(merge(union_elements(elements), *element)),
        },
        (ListElements { elements }, Leaf | Unrecorded | Struct { .. })
        | (Leaf | Unrecorded | Struct { .. }, ListElements { elements }) => List {
            element: Box::new(union_elements(elements)),
        },
        (Leaf, Leaf) => Leaf,
        (Leaf, Unrecorded) | (Unrecorded, Leaf) | (Unrecorded, Unrecorded) => Unrecorded,
        (Leaf | Unrecorded, Struct { children }) => Struct { children },
        (Struct { children }, Leaf | Unrecorded) => Struct { children },
        (Leaf | Unrecorded, List { element }) => List { element },
        (List { element }, Leaf | Unrecorded) => List { element },
        (
            Struct {
                children: mut a_children,
            },
            Struct {
                children: b_children,
            },
        ) => {
            #[allow(clippy::iter_over_hash_type)]
            // keyed rebuild: distinct children merge with fixed left/right precedence
            for (k, v) in b_children {
                let merged = match a_children.remove(&k) {
                    Some(existing) => merge(existing, v),
                    None => v,
                };
                a_children.insert(k, merged);
            }
            Struct {
                children: a_children,
            }
        }
        (List { element: a }, List { element: b }) => List {
            element: Box::new(merge(*a, *b)),
        },
        // Mismatched shapes shouldn't occur for well-typed inputs;
        // prefer the structural variant on the left.
        (Struct { children }, List { .. }) => Struct { children },
        (List { element }, Struct { .. }) => List { element },
    }
}

/// A projection bound to the stored values that index an [`ExplicitFieldsView`]
/// tree.
///
/// The stored attribute map anchors per-element authoring records
/// when the corresponding list is available. Desired attributes distinguish
/// authored elements from server additions even when legacy state recorded an
/// authored element as unrecorded. Missing or mismatched
/// stored lists use the legacy union projection. Schema-aware list pairing
/// uses the same equality as state writeback.
/// Struct paths authored in desired are retained even without prior evidence;
/// their authoring uses desired keys and legacy list unions without stored alignment.
pub struct ExplicitProjection<'a, R: ReferenceEquality> {
    stored_attributes: Option<&'a CanonicalComparisonAttributes>,
    desired: ProjectionDesired<'a>,
    explicit: &'a ExplicitFieldsViewNode,
    schema: Option<&'a ResourceSchema>,
    comparison: ComparisonContext<'a, R>,
}

/// The planning projection cannot accept independent, unmasked operands.
pub(crate) struct MaskedExplicitProjection<'a, R: ReferenceEquality> {
    projection: ExplicitProjection<'a, R>,
    masked: &'a MaskedComparisonAttributes,
}

impl<R: ReferenceEquality> MaskedExplicitProjection<'_, R> {
    pub(crate) fn current(&self) -> ProjectedAttributes {
        self.projection
            .project_attributes(self.masked.current().clone())
    }
    pub(crate) fn saved(&self) -> Option<ProjectedAttributes> {
        self.masked.saved().map(|saved| {
            self.projection.project_attributes_with_side(
                saved.clone(),
                crate::references::ReferenceSide::Saved,
            )
        })
    }
}

enum ProjectionDesired<'a> {
    Attributes(HashMap<&'a str, &'a crate::resource::SnapshotValue>),
    Conservative,
}

#[derive(Clone)]
enum ProjectionDesiredValue<'a> {
    Present(&'a crate::resource::SnapshotValue, String),
    Absent,
    Conservative,
}

/// Projection traversal exposes struct children only through effective authoring.
enum ProjectionNode<'a> {
    Opaque,
    WholeList,
    Struct(ProjectionChildren<'a>),
    LegacyList(ProjectionList<'a>),
    ListElements(&'a [ExplicitFieldsViewNode]),
}

impl<'a> From<&'a ExplicitFieldsViewNode> for ProjectionNode<'a> {
    fn from(explicit: &'a ExplicitFieldsViewNode) -> Self {
        match explicit {
            ExplicitFieldsViewNode::Leaf | ExplicitFieldsViewNode::Unrecorded => Self::Opaque,
            ExplicitFieldsViewNode::WholeList { .. } => Self::WholeList,
            ExplicitFieldsViewNode::Struct { children } => {
                Self::Struct(ProjectionChildren { prior: children })
            }
            ExplicitFieldsViewNode::List { element } => Self::LegacyList(ProjectionList {
                prior_element: element,
            }),
            ExplicitFieldsViewNode::ListElements { elements } => Self::ListElements(elements),
        }
    }
}

struct ProjectionChildren<'a> {
    prior: &'a HashMap<String, ExplicitFieldsViewNode>,
}

/// Add desired paths while preserving prior visibility and node shapes.
fn widen_authoring(
    prior: Option<&ExplicitFieldsViewNode>,
    desired: Option<ExplicitFieldsViewNode>,
) -> Option<Cow<'_, ExplicitFieldsViewNode>> {
    fn widen(
        prior: &ExplicitFieldsViewNode,
        desired: ExplicitFieldsViewNode,
    ) -> ExplicitFieldsViewNode {
        match (prior, desired) {
            (
                ExplicitFieldsViewNode::Struct { children },
                ExplicitFieldsViewNode::Struct { children: desired },
            ) => {
                let mut children = children.clone();
                #[allow(clippy::iter_over_hash_type)]
                // keyed rebuild: distinct desired children widen independently
                for (key, desired) in desired {
                    let effective = match children.remove(&key) {
                        Some(prior) => widen(&prior, desired),
                        None => desired,
                    };
                    children.insert(key, effective);
                }
                ExplicitFieldsViewNode::Struct { children }
            }
            (
                ExplicitFieldsViewNode::List { element },
                ExplicitFieldsViewNode::List { element: desired },
            ) => ExplicitFieldsViewNode::List {
                element: Box::new(widen(element, *desired)),
            },
            (
                ExplicitFieldsViewNode::ListElements { elements },
                ExplicitFieldsViewNode::List { element: desired },
            ) => ExplicitFieldsViewNode::ListElements {
                elements: elements
                    .iter()
                    .map(|prior| widen(prior, (*desired).clone()))
                    .collect(),
            },
            (
                prior @ (ExplicitFieldsViewNode::Leaf
                | ExplicitFieldsViewNode::Unrecorded
                | ExplicitFieldsViewNode::WholeList { .. }
                | ExplicitFieldsViewNode::Struct { .. }
                | ExplicitFieldsViewNode::List { .. }
                | ExplicitFieldsViewNode::ListElements { .. }),
                _,
            ) => prior.clone(),
        }
    }

    match (prior, desired) {
        (Some(prior), Some(desired)) => Some(Cow::Owned(widen(prior, desired))),
        (Some(prior), None) => Some(Cow::Borrowed(prior)),
        (None, desired) => desired.map(Cow::Owned),
    }
}

impl<'a> ProjectionChildren<'a> {
    fn effective_child(
        &self,
        key: &str,
        desired: &ProjectionDesiredValue<'_>,
    ) -> Option<Cow<'a, ExplicitFieldsViewNode>> {
        if let Some(prior) = self.prior.get(key) {
            // Preserve stored alignment here; descendants widen as projection visits them.
            return widen_authoring(Some(prior), None);
        }
        let desired = match desired {
            // Desired positions do not establish stored list alignment.
            ProjectionDesiredValue::Present(value, _) => Some(
                ExplicitFieldsViewNode::from_desired(build_from_value_conservatively(value)),
            ),
            ProjectionDesiredValue::Absent | ProjectionDesiredValue::Conservative => None,
        };
        widen_authoring(None, desired)
    }
}

struct ProjectionList<'a> {
    prior_element: &'a ExplicitFieldsViewNode,
}

struct EffectiveListElement(ExplicitFieldsViewNode);

struct AlignedListAuthoring<'a> {
    prior_elements: &'a [ExplicitFieldsViewNode],
    prior_union: &'a ExplicitFieldsViewNode,
    widened_union: &'a EffectiveListElement,
}

impl AlignedListAuthoring<'_> {
    fn for_element(
        &self,
        desired: &ProjectionDesiredValue<'_>,
        stored_pairing: ListElementPairing,
    ) -> Option<&ExplicitFieldsViewNode> {
        match (desired, stored_pairing) {
            // A paired desired value supplies only its own newly authored paths.
            (ProjectionDesiredValue::Present(_, _), _) => Some(self.prior_union),
            (ProjectionDesiredValue::Conservative, _) => Some(&self.widened_union.0),
            (ProjectionDesiredValue::Absent, ListElementPairing::Unique(index)) => {
                match &self.prior_elements[index] {
                    ExplicitFieldsViewNode::Unrecorded => None,
                    element => Some(element),
                }
            }
            (
                ProjectionDesiredValue::Absent,
                ListElementPairing::Ambiguous | ListElementPairing::Unmatched,
            ) => Some(self.prior_union),
        }
    }
}

impl ProjectionList<'_> {
    fn effective_element(&self, desired: &ProjectionDesiredValue<'_>) -> EffectiveListElement {
        let desired = match desired {
            ProjectionDesiredValue::Present(Value::Concrete(ConcreteValue::List(items)), _) => {
                Some(union_view_elements(
                    items
                        .iter()
                        .filter(|item| matches!(item, Value::Concrete(_)))
                        .map(|value| {
                            ExplicitFieldsViewNode::from_desired(build_from_value_conservatively(
                                value,
                            ))
                        }),
                ))
            }
            ProjectionDesiredValue::Present(_, _)
            | ProjectionDesiredValue::Absent
            | ProjectionDesiredValue::Conservative => None,
        };
        EffectiveListElement(
            widen_authoring(Some(self.prior_element), desired)
                .expect("a list always has prior element authoring")
                .into_owned(),
        )
    }
}

impl ProjectionDesiredValue<'_> {
    fn child(
        &self,
        key: &str,
        ty: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) -> Self {
        match self {
            Self::Present(Value::Concrete(ConcreteValue::Map(fields)), path) => {
                let child_path = if crate::diff_helpers::map_entry_is_map(ty, defs) {
                    format!("{path}[{}]", crate::parser::display_string_literal(key))
                } else {
                    format!("{path}.{key}")
                };
                fields
                    .get(key)
                    .map_or(Self::Absent, |value| Self::Present(value, child_path))
            }
            Self::Present(value, _) if crate::resource::contains_comparison_expression(value) => {
                Self::Conservative
            }
            Self::Present(_, _) | Self::Absent => Self::Absent,
            Self::Conservative => Self::Conservative,
        }
    }
}

impl<'a, R: ReferenceEquality> ExplicitProjection<'a, R> {
    /// Build a projection whose server-added classification is checked against
    /// the resource's desired attributes.
    pub(crate) fn for_desired(
        masked: &'a MaskedComparisonAttributes,
        explicit: &'a ExplicitFieldsView,
        schema: Option<&'a ResourceSchema>,
        comparison: &ComparisonContext<'a, R>,
    ) -> MaskedExplicitProjection<'a, R> {
        MaskedExplicitProjection {
            masked,
            projection: Self {
                stored_attributes: masked.saved(),
                desired: ProjectionDesired::Attributes(
                    masked
                        .desired()
                        .into_iter()
                        .map(|(key, value)| (key.as_str(), value))
                        .collect(),
                ),
                explicit: &explicit.node,
                schema,
                comparison: *comparison,
            },
        }
    }

    /// Build a projection for a path that genuinely has no desired resource.
    ///
    /// This mode never treats an `Unrecorded`-paired list element as a proven
    /// server addition, so uncertain elements remain visible.
    pub fn conservative(
        stored_attributes: &'a CanonicalComparisonAttributes,
        explicit: &'a ExplicitFieldsView,
        schema: Option<&'a ResourceSchema>,
        comparison: &ComparisonContext<'a, R>,
    ) -> Self {
        Self {
            stored_attributes: Some(stored_attributes),
            desired: ProjectionDesired::Conservative,
            explicit: &explicit.node,
            schema,
            comparison: *comparison,
        }
    }

    /// Strip unauthored fields and uniquely identified server-added list
    /// elements from `attributes`.
    ///
    /// A list element with an ambiguous or missing stored pairing is retained
    /// after applying the legacy union projection. Lists whose stored
    /// alignment is unavailable use that same fallback, so uncertainty remains
    /// visible without resurfacing unauthored fields inside retained elements.
    pub fn project_attributes(
        &self,
        attributes: CanonicalComparisonAttributes,
    ) -> ProjectedAttributes {
        self.project_attributes_with_side(attributes, crate::references::ReferenceSide::Current)
    }

    fn project_attributes_with_side(
        &self,
        attributes: CanonicalComparisonAttributes,
        side: crate::references::ReferenceSide,
    ) -> ProjectedAttributes {
        let comparison = self
            .comparison
            .with_sides(side, crate::references::ReferenceSide::Saved);
        let defs = self
            .schema
            .map(|schema| &schema.defs)
            .unwrap_or(empty_defs_for_schema_walks());
        let ProjectionNode::Struct(children) = ProjectionNode::from(self.explicit) else {
            return ProjectedAttributes::unprojected(attributes, Some(self.explicit));
        };

        let mut projected_attributes = BTreeMap::new();
        let mut projected_children = HashMap::new();
        let mut origins = crate::differ::OperandOrigins::new();
        for (key, value) in attributes {
            let attr_type = self
                .schema
                .and_then(|schema| schema.attributes.get(&key))
                .map(|attribute| &attribute.attr_type);
            let desired = match &self.desired {
                ProjectionDesired::Attributes(attributes) => attributes
                    .get(key.as_str())
                    .copied()
                    .map_or(ProjectionDesiredValue::Absent, |value| {
                        ProjectionDesiredValue::Present(value, key.clone())
                    }),
                ProjectionDesired::Conservative => ProjectionDesiredValue::Conservative,
            };
            let Some(explicit) = children.effective_child(&key, &desired) else {
                continue;
            };
            let projected = project_value(
                value,
                self.stored_attributes
                    .and_then(|attributes| attributes.get(&key)),
                desired,
                explicit.as_ref(),
                attr_type,
                defs,
                &comparison.at_path(&key),
            );
            origins.extend(projected.origins);
            projected_attributes.insert(key.clone(), projected.value);
            projected_children.insert(key, projected.authoring);
        }
        let mut projected = ProjectedAttributes::canonicalized(
            projected_attributes,
            ProjectedAuthoring::Struct {
                children: projected_children,
            },
            self.schema,
        );
        projected.origins = origins;
        projected
    }
}

/// Values produced by an [`ExplicitProjection`].
pub struct ProjectedAttributes {
    pub(crate) origins: crate::differ::OperandOrigins,
    attributes: CanonicalComparisonAttributes,
    pub(crate) authoring: ProjectedAuthoring,
}

impl ProjectedAttributes {
    fn canonicalized(
        attributes: BTreeMap<String, crate::resource::SnapshotValue>,
        authoring: ProjectedAuthoring,
        schema: Option<&ResourceSchema>,
    ) -> Self {
        let attributes = match schema {
            Some(schema) => CanonicalComparisonAttributes::canonicalize(attributes, schema),
            None => CanonicalComparisonAttributes::from_unschematized(
                crate::resource::UnschematizedComparisonAttributes::new(attributes),
            ),
        };
        Self {
            origins: crate::differ::OperandOrigins::new(),
            attributes,
            authoring,
        }
    }

    pub(crate) fn unprojected(
        attributes: CanonicalComparisonAttributes,
        explicit: Option<&ExplicitFieldsViewNode>,
    ) -> Self {
        Self {
            origins: crate::differ::OperandOrigins::new(),
            attributes,
            authoring: explicit.map_or(ProjectedAuthoring::Opaque, |explicit| {
                ProjectedAuthoring::from_unprojected(explicit)
            }),
        }
    }

    pub fn attributes(&self) -> &CanonicalComparisonAttributes {
        &self.attributes
    }

    pub(crate) fn into_comparison_parts(
        self,
    ) -> (CanonicalComparisonAttributes, crate::differ::OperandOrigins) {
        (self.attributes, self.origins)
    }

    pub fn into_attributes(self) -> CanonicalComparisonAttributes {
        self.attributes
    }
}

/// Transient authoring shape aligned to the projected value rather than to a
/// persisted state row. It is deliberately separate from [`ExplicitFieldsView`]
/// so projected list indices can never be serialized as stored indices.
pub(crate) enum ProjectedAuthoring {
    Opaque,
    WholeList,
    Struct {
        children: HashMap<String, ProjectedAuthoring>,
    },
    LegacyList {
        element: Box<ProjectedAuthoring>,
    },
    AlignedList {
        elements: Vec<ProjectedAuthoring>,
    },
    UnalignedList,
}

impl ProjectedAuthoring {
    pub(crate) fn from_unprojected(explicit: &ExplicitFieldsViewNode) -> Self {
        match explicit {
            ExplicitFieldsViewNode::Leaf | ExplicitFieldsViewNode::Unrecorded => Self::Opaque,
            ExplicitFieldsViewNode::WholeList { .. } => Self::WholeList,
            ExplicitFieldsViewNode::Struct { children } => Self::Struct {
                children: children
                    .iter()
                    .map(|(key, child)| (key.clone(), Self::from_unprojected(child)))
                    .collect(),
            },
            ExplicitFieldsViewNode::List { element } => Self::LegacyList {
                element: Box::new(Self::from_unprojected(element)),
            },
            ExplicitFieldsViewNode::ListElements { .. } => Self::UnalignedList,
        }
    }
}

struct ProjectedValue {
    value: crate::resource::SnapshotValue,
    authoring: ProjectedAuthoring,
    origins: crate::differ::OperandOrigins,
}

fn project_value<R: ReferenceEquality>(
    value: crate::resource::SnapshotValue,
    stored: Option<&crate::resource::SnapshotValue>,
    desired: ProjectionDesiredValue<'_>,
    explicit: &ExplicitFieldsViewNode,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    comparison: &ComparisonContext<'_, R>,
) -> ProjectedValue {
    let mut projected = project_value_inner(
        value,
        stored,
        desired,
        ProjectionNode::from(explicit),
        attr_type,
        defs,
        comparison,
    );
    projected
        .origins
        .entry(comparison.left_path().into())
        .or_insert_with(|| comparison.reference_operands()[0].clone());
    projected
}

fn project_value_inner<R: ReferenceEquality>(
    value: crate::resource::SnapshotValue,
    stored: Option<&crate::resource::SnapshotValue>,
    desired: ProjectionDesiredValue<'_>,
    explicit: ProjectionNode<'_>,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    comparison: &ComparisonContext<'_, R>,
) -> ProjectedValue {
    match explicit {
        ProjectionNode::Opaque => ProjectedValue {
            origins: crate::differ::OperandOrigins::new(),
            value,
            authoring: ProjectedAuthoring::Opaque,
        },
        ProjectionNode::WholeList => ProjectedValue {
            origins: crate::differ::OperandOrigins::new(),
            value,
            authoring: ProjectedAuthoring::WholeList,
        },
        ProjectionNode::Struct(children) => {
            let Value::Concrete(ConcreteValue::Map(fields)) = value else {
                return ProjectedValue {
                    origins: crate::differ::OperandOrigins::new(),
                    value,
                    authoring: ProjectedAuthoring::Opaque,
                };
            };
            let stored_fields = match stored {
                Some(Value::Concrete(ConcreteValue::Map(fields))) => Some(fields),
                _ => None,
            };
            let mut projected_fields = IndexMap::new();
            let mut projected_children = HashMap::new();
            let mut origins = crate::differ::OperandOrigins::new();
            for (key, value) in fields {
                let desired = desired.child(&key, attr_type, defs);
                let Some(child) = children.effective_child(&key, &desired) else {
                    continue;
                };
                let projected = project_value(
                    value,
                    stored_fields.and_then(|fields| fields.get(&key)),
                    desired,
                    child.as_ref(),
                    map_entry_subtype(attr_type, &key, defs),
                    defs,
                    &comparison.at_paths(&comparison.entry_paths(&key, attr_type, defs)),
                );
                origins.extend(projected.origins);
                projected_fields.insert(key.clone(), projected.value);
                projected_children.insert(key, projected.authoring);
            }
            ProjectedValue {
                origins,
                value: Value::Concrete(ConcreteValue::Map(projected_fields)),
                authoring: ProjectedAuthoring::Struct {
                    children: projected_children,
                },
            }
        }
        ProjectionNode::LegacyList(list) => match value {
            Value::Concrete(ConcreteValue::List(items)) => {
                let element = list.effective_element(&desired);
                project_legacy_list_items(items, &element, attr_type, defs, comparison)
            }
            value => ProjectedValue {
                origins: crate::differ::OperandOrigins::new(),
                value,
                authoring: ProjectedAuthoring::Opaque,
            },
        },
        ProjectionNode::ListElements(elements) => {
            let Value::Concrete(ConcreteValue::List(items)) = value else {
                return ProjectedValue {
                    origins: crate::differ::OperandOrigins::new(),
                    value,
                    authoring: ProjectedAuthoring::Opaque,
                };
            };
            let prior_union = union_view_elements(elements.iter().cloned());
            let union = ProjectionList {
                prior_element: &prior_union,
            }
            .effective_element(&desired);
            let Some(Value::Concrete(ConcreteValue::List(stored_items))) = stored else {
                return project_legacy_list_items(items, &union, attr_type, defs, comparison);
            };
            if elements.len() != stored_items.len() {
                return project_legacy_list_items(items, &union, attr_type, defs, comparison);
            }

            let item_type = list_element_type(attr_type, defs);
            let stored_pairings = pair_list_elements_with_uniqueness(
                &items,
                stored_items,
                item_type,
                defs,
                comparison,
            );
            let desired_by_current = match desired {
                ProjectionDesiredValue::Present(
                    Value::Concrete(ConcreteValue::List(desired_items)),
                    desired_path,
                ) if desired_items
                    .iter()
                    .all(|value| !crate::resource::contains_comparison_expression(value)) =>
                {
                    // Pair in the normal desired -> current direction so each
                    // desired element claims at most one current element. A
                    // lower-scoring current candidate left unclaimed by that
                    // assignment is not desired evidence; treating it as an
                    // ambiguous match would resurface provider-added siblings.
                    let desired_paths = [desired_path.clone(), comparison.left_path().into()];
                    let desired_comparison = comparison.desired_pair();
                    let desired_comparison = desired_comparison.at_paths(&desired_paths);
                    let stable_pairs = pair_list_elements(
                        desired_items,
                        &items,
                        item_type,
                        defs,
                        &desired_comparison,
                    );
                    let pairings = pair_list_elements_with_uniqueness(
                        desired_items,
                        &items,
                        item_type,
                        defs,
                        &desired_comparison,
                    );
                    let mut desired_by_current = vec![ProjectionDesiredValue::Absent; items.len()];
                    for (desired_index, (current_index, pairing)) in
                        stable_pairs.into_iter().zip(pairings).enumerate()
                    {
                        let Some(current_index) = current_index else {
                            continue;
                        };
                        desired_by_current[current_index] = match pairing {
                            ListElementPairing::Unique(unique_current_index) => {
                                debug_assert_eq!(current_index, unique_current_index);
                                ProjectionDesiredValue::Present(
                                    &desired_items[desired_index],
                                    format!("{desired_path}[{desired_index}]"),
                                )
                            }
                            ListElementPairing::Ambiguous => ProjectionDesiredValue::Conservative,
                            ListElementPairing::Unmatched => ProjectionDesiredValue::Absent,
                        };
                    }
                    desired_by_current
                }
                ProjectionDesiredValue::Present(value, _)
                    if crate::resource::contains_comparison_expression(value) =>
                {
                    vec![ProjectionDesiredValue::Conservative; items.len()]
                }
                ProjectionDesiredValue::Conservative => {
                    vec![ProjectionDesiredValue::Conservative; items.len()]
                }
                ProjectionDesiredValue::Present(_, _) | ProjectionDesiredValue::Absent => {
                    vec![ProjectionDesiredValue::Absent; items.len()]
                }
            };
            let mut projected_items = Vec::with_capacity(items.len());
            let mut origins = crate::differ::OperandOrigins::new();
            let mut projected_elements = Vec::with_capacity(items.len());
            let authoring = AlignedListAuthoring {
                prior_elements: elements,
                prior_union: &prior_union,
                widened_union: &union,
            };
            for (index, ((item, stored_pairing), desired)) in items
                .into_iter()
                .zip(stored_pairings)
                .zip(desired_by_current)
                .enumerate()
            {
                let Some(element_authoring) = authoring.for_element(&desired, stored_pairing)
                else {
                    continue;
                };
                let stored_index = match stored_pairing {
                    ListElementPairing::Unique(index) => index,
                    _ => index,
                };
                let paths = comparison.index_paths(index, stored_index);
                let output =
                    comparison.index_paths(projected_items.len(), projected_items.len())[0].clone();
                let comparison = &comparison.at_paths(&paths);
                let paired_stored = match stored_pairing {
                    ListElementPairing::Unique(stored_index) => Some(&stored_items[stored_index]),
                    ListElementPairing::Ambiguous | ListElementPairing::Unmatched => None,
                };

                let projected = project_value(
                    item,
                    paired_stored,
                    desired,
                    element_authoring,
                    item_type,
                    defs,
                    comparison,
                );
                #[allow(clippy::iter_over_hash_type)]
                // keyed rebuild: injective child-prefix replacement preserves distinct origin keys
                for (path, origin) in projected.origins {
                    let suffix = path
                        .strip_prefix(&paths[0])
                        .expect("projected child path is below its input root");
                    origins.insert(format!("{output}{suffix}"), origin);
                }
                projected_items.push(projected.value);
                projected_elements.push(projected.authoring);
            }
            ProjectedValue {
                origins,
                value: Value::Concrete(ConcreteValue::List(projected_items)),
                authoring: ProjectedAuthoring::AlignedList {
                    elements: projected_elements,
                },
            }
        }
    }
}

fn project_legacy_list_items<R: ReferenceEquality>(
    items: Vec<crate::resource::SnapshotValue>,
    element: &EffectiveListElement,
    attr_type: Option<&AttributeType>,
    defs: &BTreeMap<String, AttributeType>,
    comparison: &ComparisonContext<'_, R>,
) -> ProjectedValue {
    let item_type = list_element_type(attr_type, defs);
    let mut projected_items = Vec::with_capacity(items.len());
    let mut origins = crate::differ::OperandOrigins::new();
    // The effective union already includes desired authoring and applies to
    // every item without inventing element alignment.
    for (index, item) in items.into_iter().enumerate() {
        let projected = project_value(
            item,
            None,
            ProjectionDesiredValue::Conservative,
            &element.0,
            item_type,
            defs,
            &comparison.at_paths(&comparison.index_paths(index, index)),
        );
        origins.extend(projected.origins);
        projected_items.push(projected.value);
    }
    ProjectedValue {
        origins,
        value: Value::Concrete(ConcreteValue::List(projected_items)),
        authoring: ProjectedAuthoring::LegacyList {
            element: Box::new(ProjectedAuthoring::from_unprojected(&element.0)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resource::{ApplyTimeUnknown, DeferredValue};
    use indexmap::IndexMap;

    trait PriorAuthoring {
        fn stored(&self) -> StoredExplicit;
    }
    impl PriorAuthoring for ExplicitFields {
        fn stored(&self) -> StoredExplicit {
            StoredExplicit::from_authored(self.clone())
        }
    }
    impl PriorAuthoring for StoredExplicit {
        fn stored(&self) -> StoredExplicit {
            self.clone()
        }
    }

    fn build_carried_from_resource_for_stored_values<S, D>(
        resource: &Resource<
            S,
            crate::resource::NoPlaceholder,
            crate::resource::AbsoluteBindingAddress,
            D,
        >,
        prior_stored_attributes: &HashMap<String, Value>,
        prior_explicit: &impl PriorAuthoring,
        fresh_stored_attributes: &HashMap<String, Value>,
        schema: Option<&ResourceSchema>,
    ) -> StoredExplicit {
        let prior = prior_explicit.stored();
        super::build_carried_from_resource_for_stored_values(
            resource,
            &prior_stored_attributes
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            &prior,
            &fresh_stored_attributes
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            schema,
            &crate::differ::exact_comparison_context_for_tests(),
        )
    }

    fn pair_list_elements<D, S>(
        desired: &[D],
        saved: &[S],
        attr_type: Option<&AttributeType>,
        defs: &BTreeMap<String, AttributeType>,
    ) -> Vec<Option<usize>>
    where
        D: crate::resource::ComparisonItem,
        S: crate::resource::ComparisonItem,
    {
        crate::resource::pair_list_elements(
            desired,
            saved,
            attr_type,
            defs,
            &crate::differ::exact_comparison_context_for_tests(),
        )
    }

    fn project_against_stored(
        value: Value,
        stored: Value,
        desired: Value,
        explicit: &ExplicitFields,
    ) -> Value {
        let key = "value".to_string();
        let current_attributes = HashMap::from([(key.clone(), value)]);
        let stored_attributes = HashMap::from([(key.clone(), stored)]);
        let desired_attributes = HashMap::from([(key.clone(), desired)]);
        let current_attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(current_attributes),
        );
        let stored_attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(stored_attributes),
        );
        let desired_attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(desired_attributes),
        );
        let root = ExplicitFields::Struct {
            children: HashMap::from([(key.clone(), explicit.clone())]),
        };
        let masked = crate::resource::ResolvedIgnoreChanges::default().mask_comparison_attributes(
            &desired_attributes,
            &current_attributes,
            Some(&stored_attributes),
            None,
        );
        ExplicitProjection::for_desired(
            &masked,
            &ExplicitFieldsView::new(&root, None),
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        )
        .current()
        .into_attributes()
        .into_iter()
        .collect::<HashMap<_, _>>()
        .remove(&key)
        .expect("projected test value")
        .to_value_at("projection fixture")
        .expect("fixture values are available")
    }

    fn project(value: Value, explicit: &ExplicitFields) -> Value {
        project_conservatively_against_stored(value.clone(), value, explicit)
    }

    fn project_conservatively_against_stored(
        value: Value,
        stored: Value,
        explicit: &ExplicitFields,
    ) -> Value {
        let key = "value".to_string();
        let current_attributes = HashMap::from([(key.clone(), value)]);
        let stored_attributes = HashMap::from([(key.clone(), stored)]);
        let current_attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(current_attributes),
        );
        let stored_attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(stored_attributes),
        );
        let root = ExplicitFields::Struct {
            children: HashMap::from([(key.clone(), explicit.clone())]),
        };
        ExplicitProjection::conservative(
            &stored_attributes,
            &ExplicitFieldsView::new(&root, None),
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        )
        .project_attributes(current_attributes)
        .into_attributes()
        .into_iter()
        .collect::<HashMap<_, _>>()
        .remove(&key)
        .expect("projected test value")
        .to_value_at("projection fixture")
        .expect("fixture values are available")
    }

    fn project_attributes(
        attributes: HashMap<String, Value>,
        explicit: &ExplicitFields,
    ) -> HashMap<String, Value> {
        let attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(attributes),
        );
        ExplicitProjection::conservative(
            &attributes,
            &ExplicitFieldsView::new(explicit, None),
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        )
        .project_attributes(attributes.clone())
        .into_attributes()
        .into_iter()
        .map(|(key, value)| (key, crate::test_support::available_value(&value)))
        .collect()
    }

    fn rule(port: i64, description: Option<&str>) -> Value {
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
    }

    fn build_attribute_explicit(desired: Value, stored: Option<Value>) -> ExplicitFields {
        let resource: Resource =
            Resource::new("example.Listener", "listener").with_attribute("items", desired);
        let stored_attributes = stored
            .map(|stored| BTreeMap::from([("items".to_string(), stored)]))
            .unwrap_or_default();
        let sent = crate::executor::AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&resource),
        );
        let sent_desired = sent.sent_desired_attributes();
        let ExplicitFields::Struct { mut children } =
            build_from_resource_for_stored_values_after_send(
                &resource,
                None,
                &stored_attributes,
                &sent_desired,
                None,
                &crate::differ::exact_comparison_context_for_tests(),
            )
            .explicit
        else {
            panic!("expected resource-root Struct");
        };
        children.remove("items").expect("items authoring")
    }

    fn assert_struct_keys(explicit: &ExplicitFields, expected: &[&str]) {
        let ExplicitFields::Struct { children } = explicit else {
            panic!("expected Struct, got {explicit:?}");
        };
        assert_eq!(children.len(), expected.len());
        for key in expected {
            assert!(children.contains_key(*key), "missing authored key {key}");
        }
    }

    #[test]
    fn prior_authoring_observation_has_no_record_for_empty_or_absent_row() {
        let state = crate::value::ObservationState::read_state_file(
            &serde_json::to_vec(&serde_json::json!({
                "version": crate::state_document::CURRENT_STATE_VERSION,
                "exports_version": crate::state_document::CURRENT_EXPORTS_VERSION,
                "serial": 0,
                "lineage": "test",
                "carina_version": "test",
                "exports": {},
                "resources": [{
                    "provider": "mock",
                    "resource_type": "test.Resource",
                    "identity": "empty",
                    "current": {"kind": "none"},
                }],
            }))
            .unwrap(),
        )
        .unwrap();
        let plan = crate::plan::Plan::new();
        let empty_id = ResourceId::with_provider_identity("mock", "test.Resource", "empty", None);
        let document = state.clone().into_document();
        let empty_row = document
            .resources()
            .iter()
            .find(|row| row.id().as_inner() == &empty_id)
            .expect("empty stored row is present in the document");
        assert!(empty_row.stored_explicit.is_empty());
        for identity in ["empty", "absent"] {
            let id = ResourceId::with_provider_identity("mock", "test.Resource", identity, None);
            assert!(
                super::PriorAuthoring::from_observation_state(&state, &plan, &id)
                    .view()
                    .is_none(),
                "{identity} must have no authoring record"
            );
        }
    }

    #[test]
    fn stored_builder_uses_sent_basis_per_top_level_attribute() {
        let desired_items = Value::Concrete(ConcreteValue::List(vec![rule(80, Some("authored"))]));
        let resource: Resource = Resource::new("example.Listener", "listener")
            .with_attribute(
                "description",
                Value::Concrete(ConcreteValue::String("after".into())),
            )
            .with_attribute("items", desired_items.clone());
        let prior_stored = std::collections::BTreeMap::from([
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("before".into())),
            ),
            (
                "items".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    rule(80, Some("authored")),
                    rule(443, Some("server-default")),
                ])),
            ),
        ]);
        let create = crate::executor::AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&resource),
        );
        let create_desired = create.sent_desired_attributes();
        let prior_explicit = build_from_resource_for_stored_values_after_send(
            &resource,
            None,
            &prior_stored,
            &create_desired,
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        );
        let fresh_stored = std::collections::BTreeMap::from([
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("after".into())),
            ),
            (
                "items".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    rule(80, Some("authored")),
                    rule(443, Some("server-default")),
                    rule(22, Some("out-of-band")),
                ])),
            ),
        ]);
        let update = crate::executor::AcceptedRequest::from_update_permit_for_test(
            &crate::test_utils::prepared_write::update_permit(
                &resource,
                crate::resource::SnapshotState::existing(
                    resource.id.clone(),
                    std::collections::BTreeMap::new(),
                ),
                &["description"],
            ),
        );
        let update_desired = update.sent_desired_attributes();

        let rebuilt = build_from_resource_for_stored_values_after_send(
            &resource,
            Some(PriorStoredAuthoring {
                attributes: &prior_stored,
                stored_explicit: &prior_explicit,
            }),
            &fresh_stored,
            &update_desired,
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        );
        let ExplicitFields::Struct { children } = rebuilt.explicit else {
            panic!("expected resource-root Struct");
        };
        let ExplicitFields::ListElements { elements } = &children["items"] else {
            panic!("expected aligned item authoring");
        };
        assert_eq!(elements[1], ExplicitFields::Unrecorded);
        assert_eq!(elements[2], ExplicitFields::Leaf);
    }

    fn stored_writer(
        desired: &Resource,
        prior_values: &BTreeMap<String, Value>,
        prior: &StoredExplicit,
        fresh: &BTreeMap<String, Value>,
        basis: DesiredAuthoringBasis<'_>,
    ) -> StoredExplicit {
        build_from_resource_for_stored_values(
            desired,
            Some(PriorStoredAuthoring {
                attributes: prior_values,
                stored_explicit: prior,
            }),
            fresh,
            basis,
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        )
    }

    #[test]
    fn stored_writer_create_discards_prior_generation_authoring_and_pending() {
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new())))
            .with_attribute(
                "items",
                Value::Concrete(ConcreteValue::List(vec![rule(80, Some("old"))])),
            );
        let desired: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![rule(80, None)])),
        );
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit {
            explicit: build_from_resource(&authored),
            pending_removals: PendingRemovals::try_new([
                vec!["tags".into()],
                vec!["items".into(), "description".into()],
            ]),
        };
        let fresh = BTreeMap::from([
            (
                "tags".into(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            ),
            (
                "items".into(),
                Value::Concrete(ConcreteValue::List(vec![
                    rule(80, Some("provider-default")),
                    rule(443, None),
                ])),
            ),
        ]);
        let accepted = crate::executor::AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(&desired),
        );
        let rebuilt = stored_writer(
            &desired,
            &prior_values,
            &prior,
            &fresh,
            DesiredAuthoringBasis::Sent(accepted.sent_desired_attributes()),
        );
        assert_struct_keys(&rebuilt.explicit, &["items"]);
        assert!(rebuilt.pending_removals.is_none());
        let ExplicitFields::Struct { children } = &rebuilt.explicit else {
            panic!("expected resource-root Struct");
        };
        let ExplicitFields::ListElements { elements } = &children["items"] else {
            panic!("expected aligned item authoring");
        };
        assert_struct_keys(&elements[0], &["port"]);
        assert_eq!(elements[1], ExplicitFields::Unrecorded);
    }

    #[test]
    fn carried_keyed_attribute_omission_releases_without_pending_on_repeated_reads() {
        let schema = crate::schema::PatternResourceSchema::new("example.Listener")
            .attribute(
                crate::schema::PatternAttributeSchema::optional(
                    "settings",
                    crate::schema::PatternAttributeType::list(
                        crate::schema::PatternAttributeType::struct_(
                            "Setting",
                            vec![
                                crate::schema::PatternStructField::required(
                                    "key",
                                    crate::schema::PatternAttributeType::string(),
                                )
                                .build(),
                            ],
                        ),
                    ),
                )
                .keyed_partial_update("key")
                .build(),
            )
            .validate()
            .unwrap();
        let authored: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "settings",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(IndexMap::from([(
                    "key".into(),
                    Value::Concrete(ConcreteValue::String("a".into())),
                )])),
            )])),
        );
        let desired: Resource = Resource::new("example.Listener", "listener");
        let stored = authored.attributes.clone().into_iter().collect();
        let mut prior = StoredExplicit::from_authored(build_from_resource(&authored));
        // Clear both newly detected omissions and pending paths from a previous row.
        for pending in [None, PendingRemovals::try_new([vec!["settings".into()]])] {
            prior.pending_removals = pending;
            for _ in 0..2 {
                prior = build_from_resource_for_stored_values(
                    &desired,
                    Some(PriorStoredAuthoring {
                        attributes: &stored,
                        stored_explicit: &prior,
                    }),
                    &stored,
                    DesiredAuthoringBasis::CarriedRead,
                    Some(schema.as_schema()),
                    &crate::differ::exact_comparison_context_for_tests(),
                );
                assert_struct_keys(&prior.explicit, &[]);
                assert!(prior.pending_removals.is_none());
            }
        }
    }

    #[test]
    fn stored_writer_accepted_remove_clears_authored_and_pending_returned_defaults() {
        for (key, returned) in [
            ("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new()))),
            (
                "policy_document",
                Value::Concrete(ConcreteValue::String("default-policy".into())),
            ),
        ] {
            let authored: Resource =
                Resource::new("example.Listener", "listener").with_attribute(key, returned.clone());
            let desired: Resource = Resource::new("example.Listener", "listener");
            let fresh = BTreeMap::from([(key.to_string(), returned)]);
            let prior = StoredExplicit {
                explicit: build_from_resource(&authored),
                pending_removals: PendingRemovals::try_new([
                    vec![key.to_string()],
                    vec![key.to_string(), "old_child".to_string()],
                ]),
            };
            let accepted = crate::executor::AcceptedRequest::from_update_permit_for_test(
                &crate::test_utils::prepared_write::update_permit(
                    &desired,
                    crate::resource::SnapshotState::existing(
                        desired.id.clone(),
                        fresh
                            .iter()
                            .map(|(key, value)| (key.clone(), value.to_snapshot())),
                    ),
                    &[key],
                ),
            );
            let sent_desired = accepted.sent_desired_attributes();
            assert!(!sent_desired.contains(key));
            assert!(sent_desired.removed().contains(key));
            let rebuilt = stored_writer(
                &desired,
                &fresh,
                &prior,
                &fresh,
                DesiredAuthoringBasis::Sent(sent_desired),
            );
            assert_struct_keys(&rebuilt.explicit, &[]);
            assert!(rebuilt.pending_removals.is_none(), "{key}");
        }
    }

    #[test]
    fn stored_writer_carried_write_does_not_author_unapplied_attribute() {
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("name", Value::Concrete(ConcreteValue::String("x".into())));
        let desired = authored.clone().with_attribute(
            "description",
            Value::Concrete(ConcreteValue::String("x".into())),
        );
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        // A matching read would be adopted under decision B; this addition is unapplied.
        let fresh = desired
            .clone()
            .with_attribute(
                "description",
                Value::Concrete(ConcreteValue::String("provider-default".into())),
            )
            .attributes
            .into_iter()
            .collect();

        let rebuilt = stored_writer(
            &desired,
            &prior_values,
            &prior,
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
        );

        assert_struct_keys(&rebuilt.explicit, &["name"]);
        assert_eq!(rebuilt.explicit, prior.explicit);
        assert!(rebuilt.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_carried_write_adopts_equal_configured_attribute() {
        let tags = |owner: &str| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "Owner".to_string(),
                Value::Concrete(ConcreteValue::String(owner.into())),
            )])))
        };
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("name", Value::Concrete(ConcreteValue::String("x".into())));
        let desired = authored.clone().with_attribute("tags", tags("a"));
        // The provider already has tags, but the prior authoring record contains only name.
        let prior_values = desired.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));

        for (read_owner, expected) in [("provider-default", &authored), ("a", &desired)] {
            let fresh = desired
                .clone()
                .with_attribute("tags", tags(read_owner))
                .attributes
                .into_iter()
                .collect();
            let rebuilt = stored_writer(
                &desired,
                &prior_values,
                &prior,
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );

            assert_eq!(
                rebuilt.explicit,
                build_from_resource(expected),
                "a carried write must adopt tags only when the read equals the config (Owner={read_owner})"
            );
            assert!(rebuilt.pending_removals.is_none());
        }
    }

    #[test]
    fn stored_writer_carried_adopts_equal_nested_struct_fields_and_intersects_without_reads() {
        let settings = |description| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "details".to_string(),
                rule(80, description),
            )])))
        };
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("settings", settings(None));
        let desired = authored
            .clone()
            .with_attribute("settings", settings(Some("unapplied")));
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        for (fresh, expected) in [
            (
                desired.attributes.clone().into_iter().collect(),
                build_from_resource(&desired),
            ),
            (BTreeMap::new(), prior.explicit.clone()),
            (
                BTreeMap::from([(
                    "settings".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::new())),
                )]),
                prior.explicit.clone(),
            ),
        ] {
            let rebuilt = stored_writer(
                &desired,
                &prior_values,
                &prior,
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(rebuilt.explicit, expected);
            assert!(rebuilt.pending_removals.is_none());
        }
    }

    #[test]
    fn stored_writer_carried_adopts_equal_map_keys_independently() {
        let tags = |entries: &[(&str, &str)]| {
            Value::Concrete(ConcreteValue::Map(
                entries
                    .iter()
                    .map(|(key, value)| {
                        (
                            (*key).to_string(),
                            Value::Concrete(ConcreteValue::String((*value).into())),
                        )
                    })
                    .collect(),
            ))
        };
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("tags", tags(&[("Name", "old")]));
        let desired = authored.clone().with_attribute(
            "tags",
            tags(&[
                ("Name", "changed"),
                ("Owner", "a"),
                ("different", "desired"),
                ("missing", "desired"),
            ]),
        );
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        let fresh = BTreeMap::from([(
            "tags".into(),
            tags(&[
                ("Name", "old"),
                ("Owner", "a"),
                ("different", "provider"),
                ("server_only", "provider"),
            ]),
        )]);
        let rebuilt = stored_writer(
            &desired,
            &prior_values,
            &prior,
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
        );
        let expected =
            authored.with_attribute("tags", tags(&[("Name", "changed"), ("Owner", "a")]));
        assert_eq!(rebuilt.explicit, build_from_resource(&expected));
        assert!(rebuilt.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_carried_adopts_only_equal_paired_list_elements() {
        let authored: Resource = Resource::new("example.Listener", "listener");
        let desired = authored.clone().with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![
                rule(443, Some("equal")),
                rule(80, Some("unapplied")),
                rule(22, None),
            ])),
        );
        let fresh = BTreeMap::from([(
            "items".into(),
            Value::Concrete(ConcreteValue::List(vec![
                rule(80, Some("provider")),
                rule(443, Some("equal")),
                rule(9000, Some("server_only")),
            ])),
        )]);
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        let rebuilt = stored_writer(
            &desired,
            &fresh,
            &prior,
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(
            root_items_child(&rebuilt),
            &ExplicitFields::ListElements {
                elements: vec![
                    ExplicitFields::Unrecorded,
                    build_from_value(&rule(443, Some("equal"))),
                    ExplicitFields::Unrecorded,
                ],
            }
        );
        assert!(rebuilt.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_carried_new_list_element_requires_equality_even_with_a_partial_pair() {
        let authored: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![rule(443, None)])),
        );
        let desired = authored.clone().with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![
                rule(443, None),
                rule(80, Some("desired")),
            ])),
        );
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        for (description, adopted) in [("provider", false), ("desired", true)] {
            let fresh = BTreeMap::from([(
                "items".into(),
                Value::Concrete(ConcreteValue::List(vec![
                    rule(80, Some(description)),
                    rule(443, None),
                ])),
            )]);
            let rebuilt = stored_writer(
                &desired,
                &prior_values,
                &prior,
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(
                root_items_child(&rebuilt),
                &ExplicitFields::ListElements {
                    elements: vec![
                        if adopted {
                            build_from_value(&rule(80, Some(description)))
                        } else {
                            ExplicitFields::Unrecorded
                        },
                        build_from_value(&rule(443, None)),
                    ],
                }
            );
            assert!(rebuilt.pending_removals.is_none());
        }
    }

    #[test]
    fn stored_writer_carried_does_not_adopt_unknown_or_deferred_desired_values() {
        let authored: Resource = Resource::new("example.Listener", "listener");
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        for deferred in [
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
            Value::Deferred(DeferredValue::Interpolation(vec![
                crate::resource::InterpolationPart::Literal("same".into()),
            ])),
        ] {
            let desired = authored
                .clone()
                .with_attribute("opaque", deferred.clone())
                .with_attribute(
                    "nested",
                    Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                        "unknown".into(),
                        deferred.clone(),
                    )]))),
                )
                .with_attribute(
                    "items",
                    Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::Map(IndexMap::from([
                            ("port".into(), Value::Concrete(ConcreteValue::Int(80))),
                            ("unknown".into(), deferred),
                        ])),
                    )])),
                );
            // Identical deferred representations still grant no authoring.
            let fresh = desired.attributes.clone().into_iter().collect();
            let rebuilt = stored_writer(
                &desired,
                &BTreeMap::new(),
                &prior,
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(rebuilt, prior);
        }
    }

    #[test]
    fn stored_writer_carried_deferred_list_keeps_pending_until_concrete() {
        let base: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("after".into())),
        );
        let mut fresh = BTreeMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![rule(80, Some("old"))])),
        )]);
        fresh.insert("name".to_string(), base.attributes["name"].clone());
        let concrete = base.clone().with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![rule(80, None)])),
        );
        // The accepted request sent a sibling attribute, not the deferred list.
        let accepted = crate::executor::AcceptedRequest::from_update_permit_for_test(
            &crate::test_utils::prepared_write::update_permit(
                &base,
                crate::resource::SnapshotState::existing(base.id.clone(), BTreeMap::new()),
                &["name"],
            ),
        );
        for deferred in [
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
            Value::resource_ref("producer", "items", Vec::new()).resolve_root_for_test(),
            Value::Deferred(DeferredValue::Interpolation(vec![
                crate::resource::InterpolationPart::Literal("pending".into()),
            ])),
        ] {
            let desired = base.clone().with_attribute("items", deferred);
            let prior = pending_prior(&[&["description"]]);
            for basis in [
                DesiredAuthoringBasis::CarriedRead,
                DesiredAuthoringBasis::Sent(accepted.sent_desired_attributes()),
            ] {
                let carried = stored_writer(&desired, &fresh, &prior, &fresh, basis);
                assert_eq!(carried.pending_removals, prior.pending_removals);
                assert_eq!(
                    root_items_child(&carried),
                    &ExplicitFields::Leaf,
                    "a deferred desired list must grant no new authoring"
                );

                let carried = stored_writer(
                    &concrete,
                    &fresh,
                    &carried,
                    &fresh,
                    DesiredAuthoringBasis::CarriedRead,
                );
                assert_eq!(carried.pending_removals, prior.pending_removals);
                assert_eq!(carried.explicit, build_from_resource(&concrete));
                let current = fresh.clone().into_iter().collect();
                let diff =
                    pending_removal_view_diff(&concrete, &current, &current, &carried.view().node);
                assert!(
                    matches!(diff, crate::differ::Diff::Update { ref changed_attributes, .. }
                        if changed_attributes == &["items".to_string()]),
                    "the removal must still update the list once desired is concrete: {diff:?}"
                );
            }
        }
    }

    #[test]
    fn stored_writer_carried_deferred_pending_position_grants_no_authoring() {
        let deferred = Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            crate::resource::PendingReRead::not_found(),
        )));
        for (desired_value, fresh_value, path) in [
            (deferred.clone(), rule(80, Some("old")), vec!["description"]),
            (
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "description".into(),
                    deferred.clone(),
                )]))),
                rule(80, Some("old")),
                vec!["description"],
            ),
            (
                Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                    ConcreteValue::Map(IndexMap::from([("description".into(), deferred.clone())])),
                )])),
                Value::Concrete(ConcreteValue::List(vec![rule(80, Some("old"))])),
                vec!["description"],
            ),
            (deferred, rule(80, Some("old")), vec![]),
        ] {
            let base: Resource = Resource::new("example.Listener", "listener");
            let desired = base.clone().with_attribute("settings", desired_value);
            let fresh = BTreeMap::from([("settings".to_string(), fresh_value)]);
            let prior = StoredExplicit {
                explicit: build_from_resource(&base),
                pending_removals: PendingRemovals::try_new([std::iter::once("settings")
                    .chain(path)
                    .map(str::to_owned)
                    .collect()]),
            };
            let carried = stored_writer(
                &desired,
                &fresh,
                &prior,
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(
                carried, prior,
                "unknown positions must keep pending paths without authoring"
            );
        }
    }

    #[test]
    fn stored_writer_carried_adopts_schema_equal_enum_aliases_at_nested_positions() {
        use crate::schema::{
            PatternAttributeSchema as AttributeSchema, PatternAttributeType as AttributeType,
            PatternResourceSchema as ResourceSchema, PatternStructField as StructField,
        };
        let effect_type = AttributeType::enum_(
            crate::schema::TypeIdentity::bare("Effect"),
            Some(vec!["Allow".into()]),
            vec![("Allow".into(), "allow".into())],
            None,
            None,
        );
        let item_type = AttributeType::struct_(
            "Statement",
            vec![StructField::optional("effect", effect_type.clone()).build()],
        );
        let schema = ResourceSchema::new("example.Listener")
            .attribute(AttributeSchema::optional("effect", effect_type.clone()).build())
            .attribute(AttributeSchema::optional("settings", item_type.clone()).build())
            .attribute(AttributeSchema::optional("labels", AttributeType::map(effect_type)).build())
            .attribute(
                AttributeSchema::optional("items", AttributeType::unordered_list(item_type))
                    .build(),
            )
            .validate()
            .unwrap();
        let resource = |effect: Value| -> Resource {
            let item = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "effect".into(),
                effect.clone(),
            )])));
            Resource::new("example.Listener", "listener")
                .with_attribute("effect", effect)
                .with_attribute("settings", item.clone())
                .with_attribute("labels", item.clone())
                .with_attribute("items", Value::Concrete(ConcreteValue::List(vec![item])))
        };
        let desired = resource(Value::Concrete(ConcreteValue::enum_identifier("allow")));
        let fresh = resource(Value::Concrete(ConcreteValue::String("Allow".into())))
            .attributes
            .into_iter()
            .collect();
        let prior = build_from_resource(&Resource::new("example.Listener", "listener"));
        let rebuilt = build_from_resource_for_stored_values(
            &desired,
            Some(PriorStoredAuthoring {
                attributes: &fresh,
                stored_explicit: &StoredExplicit::from_authored(prior.clone()),
            }),
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
            Some(schema.as_schema()),
            &crate::differ::exact_comparison_context_for_tests(),
        );
        assert_eq!(rebuilt.explicit, build_from_resource(&desired));
        assert!(rebuilt.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_carried_adopts_equal_keyed_element_then_omission_releases_it() {
        use crate::schema::{
            PatternAttributeSchema as AttributeSchema, PatternAttributeType as AttributeType,
            PatternResourceSchema as ResourceSchema, PatternStructField as StructField,
        };
        let schema = ResourceSchema::new("example.Listener")
            .attribute(
                AttributeSchema::optional(
                    "settings",
                    AttributeType::list(AttributeType::struct_(
                        "Setting",
                        vec![
                            StructField::required("key", AttributeType::string()).build(),
                            StructField::required("value", AttributeType::string()).build(),
                        ],
                    )),
                )
                .keyed_partial_update("key")
                .build(),
            )
            .validate()
            .unwrap();
        let authored: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "settings",
            Value::Concrete(ConcreteValue::List(vec![keyed_value("a", "one")])),
        );
        let desired = authored.clone().with_attribute(
            "settings",
            Value::Concrete(ConcreteValue::List(vec![
                keyed_value("a", "one"),
                keyed_value("server", "default"),
            ])),
        );
        let fresh_elements = vec![keyed_value("server", "default"), keyed_value("a", "one")];
        let fresh = BTreeMap::from([(
            "settings".into(),
            Value::Concrete(ConcreteValue::List(fresh_elements.clone())),
        )]);
        let prior = ExplicitFields::Struct {
            children: HashMap::from([(
                "settings".into(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Unrecorded, authored_keyed_value()],
                },
            )]),
        };
        let mut adopted = build_from_resource_for_stored_values(
            &desired,
            Some(PriorStoredAuthoring {
                attributes: &fresh,
                stored_explicit: &StoredExplicit::from_authored(prior.clone()),
            }),
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
            Some(schema.as_schema()),
            &crate::differ::exact_comparison_context_for_tests(),
        );
        let ExplicitFields::Struct { children } = &adopted.explicit else {
            panic!("expected resource-root Struct");
        };
        assert_eq!(
            children["settings"],
            ExplicitFields::ListElements {
                elements: vec![authored_keyed_value(), authored_keyed_value()],
            }
        );

        let mut registry = crate::schema::SchemaRegistry::new();
        registry.insert(&authored.id.provider, schema.clone());
        let current = crate::resource::into_plan_input_current_map_from_states(
            HashMap::from([(
                authored.id.clone(),
                crate::resource::State::existing(authored.id.clone(), fresh.clone())
                    .with_identifier("listener-id"),
            )]),
            &registry,
            std::slice::from_ref(&authored),
        );
        let saved = crate::test_support::raw_saved_attrs(HashMap::from([(
            authored.id.clone(),
            fresh
                .iter()
                .map(|(key, value)| (key.clone(), value.to_snapshot()))
                .collect(),
        )]))
        .lift(&registry);
        let plan = crate::differ::create_plan_for_test(
            &[crate::resource::ResolvedResource::new(
                authored.clone().into_value_snapshot(),
            )],
            &[],
            &crate::provider::ProviderRouter::new(),
            crate::differ::PlanPriorStates::new(&current, &crate::differ::Orphans::new()),
            &HashMap::new(),
            &registry,
            &saved,
            &HashMap::from([(authored.id.clone(), adopted.view())]),
            &[],
        )
        .unwrap();
        let [effect] = plan.effects() else {
            panic!("omitting the adopted key must plan exactly one release: {plan:?}");
        };
        let release = effect
            .as_release_list_keys()
            .expect("omitting an adopted keyed element must release it");
        assert_eq!(release.keys()[0].key(), "server");
        adopted
            .release_list_keys(release, release.key_field(), &fresh_elements)
            .unwrap();
        assert_eq!(adopted.explicit, prior);
        assert!(adopted.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_update_authors_sent_or_equal_unsent_additions() {
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("name", Value::Concrete(ConcreteValue::String("x".into())))
            .with_attribute("settings", rule(80, None));
        let desired = authored
            .clone()
            .with_attribute("name", Value::Concrete(ConcreteValue::String("y".into())))
            .with_attribute("settings", rule(80, Some("unapplied")))
            .with_attribute(
                "description",
                Value::Concrete(ConcreteValue::String("unapplied".into())),
            );
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        for changed in [vec!["name"], vec!["name", "settings", "description"]] {
            let accepted = crate::executor::AcceptedRequest::from_update_permit_for_test(
                &crate::test_utils::prepared_write::update_permit(
                    &desired,
                    crate::resource::SnapshotState::existing(
                        desired.id.clone(),
                        authored
                            .attributes
                            .iter()
                            .map(|(key, value)| (key.clone(), value.to_snapshot())),
                    ),
                    &changed,
                ),
            );
            for read_description in ["unapplied", "provider-default"] {
                let fresh = desired
                    .clone()
                    .with_attribute("settings", rule(80, Some(read_description)))
                    .with_attribute(
                        "description",
                        Value::Concrete(ConcreteValue::String(read_description.into())),
                    )
                    .attributes
                    .into_iter()
                    .collect();
                let rebuilt = stored_writer(
                    &desired,
                    &prior_values,
                    &prior,
                    &fresh,
                    DesiredAuthoringBasis::Sent(accepted.sent_desired_attributes()),
                );
                let expected = if changed.len() > 1 || read_description == "unapplied" {
                    build_from_resource(&desired)
                } else {
                    prior.explicit.clone()
                };
                assert_eq!(rebuilt.explicit, expected);
                assert!(rebuilt.pending_removals.is_none());
            }
        }
    }

    #[test]
    fn stored_writer_carried_seeds_unrecorded_root_field_and_paired_element() {
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("settings", rule(80, Some("desired")))
            .with_attribute(
                "items",
                Value::Concrete(ConcreteValue::List(vec![rule(443, Some("desired"))])),
            );
        let mut fresh: BTreeMap<_, _> = desired.attributes.clone().into_iter().collect();
        fresh.insert("provider_only".into(), rule(22, Some("default")));
        for explicit in [
            ExplicitFields::Unrecorded,
            ExplicitFields::Struct {
                children: HashMap::from([
                    ("settings".into(), ExplicitFields::Unrecorded),
                    (
                        "items".into(),
                        ExplicitFields::ListElements {
                            elements: vec![ExplicitFields::Unrecorded],
                        },
                    ),
                ]),
            },
        ] {
            let rebuilt = stored_writer(
                &desired,
                &fresh,
                &StoredExplicit::from_authored(explicit),
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(rebuilt.explicit, build_from_resource(&desired));
            assert!(rebuilt.pending_removals.is_none());
        }
    }

    fn assert_carried_leaf_matches_create_authoring(
        desired: &Resource,
        prior_explicit: ExplicitFields,
        prior_values: &BTreeMap<String, Value>,
    ) {
        let prior = StoredExplicit::from_authored(prior_explicit);
        assert!(prior.pending_removals.is_none());
        let accepted = crate::executor::AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit(desired),
        );
        // Cover both carry_node with a read and intersect_carried_authoring
        // without one. Prior Leaf authors every configured descendant even
        // when the read cannot supply equality evidence for that descendant.
        for fresh in [prior_values, &BTreeMap::new()] {
            let created = stored_writer(
                desired,
                prior_values,
                &prior,
                fresh,
                DesiredAuthoringBasis::Sent(accepted.sent_desired_attributes()),
            );
            let ExplicitFields::Struct { children } = &created.explicit else {
                panic!("Create must author a resource-root Struct");
            };
            assert!(children.values().all(|child| matches!(
                child,
                ExplicitFields::Struct { .. }
                    | ExplicitFields::List { .. }
                    | ExplicitFields::ListElements { .. }
            )));
            let carried = stored_writer(
                desired,
                prior_values,
                &prior,
                fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(
                carried.explicit, created.explicit,
                "prior Leaf intersected with config must narrow to Create authoring (prior={prior:?}, fresh={fresh:?})"
            );
            assert!(carried.pending_removals.is_none());
        }
    }

    #[test]
    fn stored_writer_carried_leaf_struct_narrows_to_create_authoring() {
        let settings = |description| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "details".to_string(),
                rule(80, description),
            )])))
        };
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("settings", settings(None));
        let fresh = BTreeMap::from([("settings".to_string(), settings(Some("server-default")))]);
        let prior = ExplicitFields::Struct {
            children: HashMap::from([("settings".into(), ExplicitFields::Leaf)]),
        };

        assert_carried_leaf_matches_create_authoring(&desired, prior, &fresh);
    }

    #[test]
    fn stored_writer_carried_leaf_list_narrows_to_create_authoring() {
        let desired: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![rule(443, None)])),
        );
        let fresh = BTreeMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![rule(443, Some("server-default"))])),
        )]);
        for items_prior in [
            ExplicitFields::Leaf,
            ExplicitFields::List {
                element: Box::new(ExplicitFields::Leaf),
            },
            ExplicitFields::ListElements {
                elements: vec![ExplicitFields::Leaf],
            },
        ] {
            let prior = ExplicitFields::Struct {
                children: HashMap::from([("items".into(), items_prior)]),
            };
            assert_carried_leaf_matches_create_authoring(&desired, prior, &fresh);
        }
    }

    #[test]
    fn stored_writer_carried_root_leaf_narrows_to_create_authoring() {
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("settings", rule(80, None))
            .with_attribute(
                "items",
                Value::Concrete(ConcreteValue::List(vec![rule(443, None)])),
            );
        let fresh = BTreeMap::from([
            ("settings".to_string(), rule(80, Some("server-default"))),
            (
                "items".to_string(),
                Value::Concrete(ConcreteValue::List(vec![rule(443, Some("server-default"))])),
            ),
            ("provider_only".to_string(), rule(22, None)),
        ]);

        assert_carried_leaf_matches_create_authoring(&desired, ExplicitFields::Leaf, &fresh);
    }

    #[test]
    fn stored_writer_carried_without_prior_keeps_desired_read_fallback() {
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("settings", rule(80, None))
            .with_attribute(
                "items",
                Value::Concrete(ConcreteValue::List(vec![rule(443, None)])),
            );
        let fresh = BTreeMap::from([
            ("settings".to_string(), rule(80, Some("default"))),
            (
                "items".to_string(),
                Value::Concrete(ConcreteValue::List(vec![rule(443, None), rule(22, None)])),
            ),
            ("provider_only".to_string(), rule(8080, None)),
        ]);
        let comparison = crate::differ::exact_comparison_context_for_tests();
        let carried = build_from_resource_for_stored_values(
            &desired,
            None,
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
            None,
            &comparison,
        );
        let read = build_from_resource_for_stored_values(
            &desired,
            None,
            &fresh,
            DesiredAuthoringBasis::DesiredRead,
            None,
            &comparison,
        );
        assert_eq!(carried, read);
        assert_struct_keys(&carried.explicit, &["settings", "items"]);
        let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
            panic!("expected authoring indexed by stored list");
        };
        assert_struct_keys(&elements[0], &["port"]);
        assert_eq!(elements[1], ExplicitFields::Leaf);
        assert!(carried.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_carried_empty_map_key_removal_keeps_other_pending_paths() {
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute(
                "labels",
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    String::new(),
                    Value::Concrete(ConcreteValue::String("old".into())),
                )]))),
            )
            .with_attribute("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new())));
        let desired: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "labels",
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        );
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        let carried = stored_writer(
            &desired,
            &prior_values,
            &prior,
            &prior_values,
            DesiredAuthoringBasis::CarriedRead,
        );

        assert_eq!(carried.explicit, build_from_resource(&desired));
        assert_eq!(
            serde_json::to_value(&carried.pending_removals).unwrap(),
            serde_json::json!([["labels", ""], ["tags"]])
        );
        let repeated = stored_writer(
            &desired,
            &prior_values,
            &carried,
            &prior_values,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(repeated, carried);
    }

    #[test]
    fn stored_writer_carried_removals_survive_repeated_reads_and_clear_independently() {
        let settings = |description| {
            let mut fields = IndexMap::from([(
                "enabled".to_string(),
                Value::Concrete(ConcreteValue::Bool(true)),
            )]);
            if description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String("old".into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("settings", settings(true))
            .with_attribute("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new())));
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("settings", settings(false));
        let prior_values = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        let first = stored_writer(
            &desired,
            &prior_values,
            &prior,
            &prior_values,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(first.explicit, build_from_resource(&desired));
        assert_eq!(
            serde_json::to_value(&first.pending_removals).unwrap(),
            serde_json::json!([["settings", "description"], ["tags"]])
        );
        let second = stored_writer(
            &desired,
            &prior_values,
            &first,
            &prior_values,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(second, first);
        let partial = BTreeMap::from([
            ("settings".to_string(), settings(false)),
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            ),
        ]);
        let progressed = stored_writer(
            &desired,
            &prior_values,
            &second,
            &partial,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(
            serde_json::to_value(&progressed.pending_removals).unwrap(),
            serde_json::json!([["tags"]])
        );
        let gone = desired.attributes.clone().into_iter().collect();
        let converged = stored_writer(
            &desired,
            &partial,
            &progressed,
            &gone,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(converged.explicit, build_from_resource(&desired));
        assert!(converged.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_reauthored_paths_clear_pending_on_success_failure_and_unsent_write() {
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new())))
            .with_attribute("settings", rule(80, Some("rewritten")));
        let fresh = BTreeMap::from([
            (
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            ),
            ("settings".to_string(), rule(80, Some("old"))),
        ]);
        let prior = StoredExplicit {
            explicit: ExplicitFields::Struct {
                children: HashMap::new(),
            },
            pending_removals: PendingRemovals::try_new([
                vec!["tags".to_string()],
                vec!["settings".to_string(), "description".to_string()],
            ]),
        };
        for changed in [vec!["tags", "settings"], vec![]] {
            let accepted = crate::executor::AcceptedRequest::from_update_permit_for_test(
                &crate::test_utils::prepared_write::update_permit(
                    &desired,
                    crate::resource::SnapshotState::existing(desired.id.clone(), BTreeMap::new()),
                    &changed,
                ),
            );
            for basis in [
                DesiredAuthoringBasis::Sent(accepted.sent_desired_attributes()),
                DesiredAuthoringBasis::CarriedRead,
            ] {
                let expected = if matches!(&basis, DesiredAuthoringBasis::Sent(_))
                    && !changed.is_empty()
                {
                    build_from_resource(&desired)
                } else {
                    build_from_resource(&desired.clone().with_attribute("settings", rule(80, None)))
                };
                let rebuilt = stored_writer(&desired, &fresh, &prior, &fresh, basis);
                assert_eq!(rebuilt.explicit, expected);
                assert!(rebuilt.pending_removals.is_none());
            }
        }
    }

    #[test]
    fn stored_writer_import_drops_prior_pending_even_when_read_still_has_removed_key() {
        let desired: Resource = Resource::new("example.Listener", "listener");
        let prior = StoredExplicit {
            explicit: ExplicitFields::Struct {
                children: HashMap::from([("tags".to_string(), ExplicitFields::Leaf)]),
            },
            pending_removals: PendingRemovals::try_new([vec!["tags".to_string()]]),
        };
        let fresh = BTreeMap::from([(
            "tags".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        )]);
        let rebuilt = stored_writer(
            &desired,
            &fresh,
            &prior,
            &fresh,
            DesiredAuthoringBasis::DesiredRead,
        );
        assert_struct_keys(&rebuilt.explicit, &[]);
        assert!(rebuilt.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_authored_opaque_ancestor_clears_pending_descendant() {
        let desired: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "settings",
            Value::Concrete(ConcreteValue::String("new".into())),
        );
        let fresh = BTreeMap::from([("settings".to_string(), rule(80, Some("old")))]);
        let prior = StoredExplicit {
            explicit: ExplicitFields::Struct {
                children: HashMap::new(),
            },
            pending_removals: PendingRemovals::try_new([vec![
                "settings".to_string(),
                "description".to_string(),
            ]]),
        };
        let rebuilt = stored_writer(
            &desired,
            &fresh,
            &prior,
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(rebuilt.explicit, prior.explicit);
        assert!(rebuilt.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_applied_unsent_attributes_keep_pending_removals() {
        let authored: Resource = Resource::new("example.Listener", "listener")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("before".into())),
            )
            .with_attribute("settings", rule(80, Some("old")))
            .with_attribute("tags", Value::Concrete(ConcreteValue::Map(IndexMap::new())));
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("after".into())),
            )
            .with_attribute("settings", rule(80, None));
        let fresh: BTreeMap<_, _> = authored.attributes.clone().into_iter().collect();
        let prior = StoredExplicit::from_authored(build_from_resource(&authored));
        let accepted = crate::executor::AcceptedRequest::from_update_permit_for_test(
            &crate::test_utils::prepared_write::update_permit(
                &desired,
                crate::resource::SnapshotState::existing(
                    desired.id.clone(),
                    fresh
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_snapshot())),
                ),
                &["name"],
            ),
        );
        let rebuilt = stored_writer(
            &desired,
            &fresh,
            &prior,
            &fresh,
            DesiredAuthoringBasis::Sent(accepted.sent_desired_attributes()),
        );
        assert_eq!(rebuilt.explicit, build_from_resource(&desired));
        assert_eq!(
            serde_json::to_value(&rebuilt.pending_removals).unwrap(),
            serde_json::json!([["settings", "description"], ["tags"]])
        );
    }

    #[test]
    fn stored_writer_successfully_sent_list_clears_every_pending_descendant() {
        let desired: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![rule(80, None), rule(80, None)])),
        );
        let fresh = BTreeMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                rule(80, Some("old")),
                rule(80, Some("old")),
            ])),
        )]);
        let prior = pending_prior(&[&["description"], &["nested", "tag"]]);
        let accepted = crate::executor::AcceptedRequest::from_update_permit_for_test(
            &crate::test_utils::prepared_write::update_permit(
                &desired,
                crate::resource::SnapshotState::existing(
                    desired.id.clone(),
                    fresh
                        .iter()
                        .map(|(key, value)| (key.clone(), value.to_snapshot())),
                ),
                &["items"],
            ),
        );
        let rebuilt = stored_writer(
            &desired,
            &fresh,
            &prior,
            &fresh,
            DesiredAuthoringBasis::Sent(accepted.sent_desired_attributes()),
        );
        assert!(rebuilt.pending_removals.is_none());
        let ExplicitFields::ListElements { elements } = root_items_child(&rebuilt) else {
            panic!("sent list must retain desired authoring aligned to the read");
        };
        for element in elements {
            assert_struct_keys(element, &["port"]);
        }
    }

    #[test]
    fn stored_writer_list_pending_is_not_cleared_by_a_different_desired_peer() {
        let desired: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![
                rule(80, None),
                rule(80, Some("b")),
            ])),
        );
        let fresh = BTreeMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![
                rule(80, Some("a")),
                rule(80, Some("b")),
            ])),
        )]);
        let mut prior = pending_prior(&[&["description"]]);
        for _ in 0..2 {
            prior = stored_writer(
                &desired,
                &fresh,
                &prior,
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(prior.pending_removals, pending_items(&[&["description"]]));
        }
    }

    #[test]
    fn stored_writer_nested_list_pending_survives_until_its_element_counts_converge() {
        let group = |description| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                ("id".to_string(), Value::Concrete(ConcreteValue::Int(1))),
                (
                    "rules".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![
                        rule(80, description),
                        rule(443, Some("kept")),
                    ])),
                ),
            ])))
        };
        let desired: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "groups",
            Value::Concrete(ConcreteValue::List(vec![group(None)])),
        );
        let fresh = BTreeMap::from([(
            "groups".to_string(),
            Value::Concrete(ConcreteValue::List(vec![group(Some("old"))])),
        )]);
        let mut prior = StoredExplicit {
            explicit: build_from_read_resource_for_stored_values(
                &desired,
                &fresh,
                None,
                &crate::differ::exact_comparison_context_for_tests(),
            ),
            pending_removals: PendingRemovals::try_new([vec![
                "groups".to_string(),
                "rules".to_string(),
                "description".to_string(),
            ]]),
        };
        for _ in 0..2 {
            let rebuilt = stored_writer(
                &desired,
                &fresh,
                &prior,
                &fresh,
                DesiredAuthoringBasis::CarriedRead,
            );
            assert_eq!(rebuilt.pending_removals, prior.pending_removals);
            prior = rebuilt;
        }
        let converged = desired.attributes.clone().into_iter().collect();
        let rebuilt = stored_writer(
            &desired,
            &fresh,
            &prior,
            &converged,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert!(rebuilt.pending_removals.is_none());
    }

    #[test]
    fn stored_writer_v21_pending_path_crossing_nested_list_retries_until_removed() {
        let sub = |id, has_x| {
            let mut fields =
                IndexMap::from([("id".to_string(), Value::Concrete(ConcreteValue::Int(id)))]);
            if has_x {
                fields.insert("x".to_string(), Value::Concrete(ConcreteValue::Int(1)));
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let rules = |removed_x_is_live, other_x_is_live| {
            Value::Concrete(ConcreteValue::List(
                [1, 2]
                    .into_iter()
                    .map(|id| {
                        Value::Concrete(ConcreteValue::Map(IndexMap::from([
                            ("id".to_string(), Value::Concrete(ConcreteValue::Int(id))),
                            (
                                "sub".to_string(),
                                Value::Concrete(ConcreteValue::List(vec![
                                    sub(10, removed_x_is_live),
                                    sub(20, other_x_is_live),
                                ])),
                            ),
                        ])))
                    })
                    .collect(),
            ))
        };
        let desired: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("rules", rules(false, true));
        let fresh = BTreeMap::from([("rules".to_string(), rules(true, true))]);
        // A v21 outer whole-value with pending [["sub", "x"]] converts to
        // a Leaf plus the resource-rooted pending path ["rules", "sub", "x"].
        let prior = StoredExplicit {
            explicit: ExplicitFields::Struct {
                children: HashMap::from([("rules".to_string(), ExplicitFields::Leaf)]),
            },
            pending_removals: PendingRemovals::try_new([vec![
                "rules".to_string(),
                "sub".to_string(),
                "x".to_string(),
            ]]),
        };
        // D7 accepts a wider retry for v21-converted rows; a removal must
        // never be lost. origin/main dropped this path because every outer
        // element still contains sub[*].x and the outer occurrence counts
        // are equal; the removal is visible only inside the nested list.
        let carried = stored_writer(
            &desired,
            &fresh,
            &prior,
            &fresh,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert_eq!(
            carried.pending_removals, prior.pending_removals,
            "the nested removal must survive equal outer occurrence counts"
        );
        let current = fresh.clone().into_iter().collect();
        let diff = pending_removal_view_diff(&desired, &current, &current, &carried.view().node);
        assert!(
            matches!(diff, crate::differ::Diff::Update { ref changed_attributes, .. }
                if changed_attributes == &["rules".to_string()]),
            "the pending nested removal must update the outer list: {diff:?}"
        );

        // Remove the remaining authored x occurrences too, then confirm the
        // provider read contains no x anywhere under the pending path.
        let desired = desired.with_attribute("rules", rules(false, false));
        let absent = desired.attributes.clone().into_iter().collect();
        let converged = stored_writer(
            &desired,
            &fresh,
            &carried,
            &absent,
            DesiredAuthoringBasis::CarriedRead,
        );
        assert!(
            converged.pending_removals.is_none(),
            "a pending path absent from every inner element must clear"
        );
        let current = absent.into_iter().collect();
        let diff = pending_removal_view_diff(&desired, &current, &current, &converged.view().node);
        assert!(
            matches!(diff, crate::differ::Diff::NoChange(_)),
            "the converged read must stop retrying the outer list: {diff:?}"
        );
    }

    fn pending_items(paths: &[&[&str]]) -> Option<PendingRemovals> {
        PendingRemovals::try_new(paths.iter().map(|path| {
            std::iter::once("items".to_string())
                .chain(path.iter().map(|segment| (*segment).to_string()))
                .collect()
        }))
    }

    fn pending_prior(paths: &[&[&str]]) -> StoredExplicit {
        StoredExplicit {
            explicit: ExplicitFields::Struct {
                children: HashMap::from([("items".to_string(), ExplicitFields::Leaf)]),
            },
            pending_removals: pending_items(paths),
        }
    }

    fn carried_items_explicit(
        desired_items: Vec<Value>,
        prior_items: Vec<Value>,
        prior_explicit: &impl PriorAuthoring,
        fresh_items: Vec<Value>,
    ) -> StoredExplicit {
        carried_items_explicit_with_schema(
            desired_items,
            prior_items,
            prior_explicit,
            fresh_items,
            None,
        )
    }

    fn carried_items_explicit_with_schema(
        desired_items: Vec<Value>,
        prior_items: Vec<Value>,
        prior_explicit: &impl PriorAuthoring,
        fresh_items: Vec<Value>,
        schema: Option<&ResourceSchema>,
    ) -> StoredExplicit {
        let resource: Resource = Resource::new("example.Listener", "listener")
            .with_attribute("items", Value::Concrete(ConcreteValue::List(desired_items)));
        let prior_stored = HashMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(prior_items)),
        )]);
        let fresh_stored = HashMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(fresh_items)),
        )]);
        build_carried_from_resource_for_stored_values(
            &resource,
            &prior_stored,
            prior_explicit,
            &fresh_stored,
            schema,
        )
    }

    fn root_items_child(explicit: &StoredExplicit) -> &ExplicitFields {
        let ExplicitFields::Struct { children } = &explicit.explicit else {
            panic!("expected resource-root Struct, got {explicit:?}");
        };
        &children["items"]
    }

    #[test]
    fn leaf_is_default() {
        let e: ExplicitFields = Default::default();
        assert!(matches!(e, ExplicitFields::Leaf));
    }

    #[test]
    fn struct_round_trips_via_serde() {
        let e = ExplicitFields::Struct {
            children: HashMap::from([
                ("a".into(), ExplicitFields::Leaf),
                (
                    "b".into(),
                    ExplicitFields::Struct {
                        children: HashMap::from([("nested".into(), ExplicitFields::Leaf)]),
                    },
                ),
            ]),
        };
        let json = serde_json::to_string(&e).unwrap();
        let back: ExplicitFields = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }

    #[test]
    fn list_round_trips_via_serde() {
        let e = ExplicitFields::List {
            element: Box::new(ExplicitFields::Struct {
                children: HashMap::from([("id".into(), ExplicitFields::Leaf)]),
            }),
        };
        let json = serde_json::to_string(&e).unwrap();
        let back: ExplicitFields = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }

    #[test]
    fn list_elements_round_trips_with_exact_serde_kind() {
        let e = ExplicitFields::ListElements {
            elements: vec![ExplicitFields::Leaf, ExplicitFields::Unrecorded],
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(
            json,
            r#"{"kind":"list-elements","elements":[{"kind":"leaf"},{"kind":"unrecorded"}]}"#
        );
        let back: ExplicitFields = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }

    fn pending_removal_view_diff(
        desired: &Resource,
        current: &HashMap<String, Value>,
        saved: &HashMap<String, Value>,
        view: &ExplicitFieldsViewNode,
    ) -> crate::differ::Diff {
        let current = crate::resource::State::existing(desired.id.clone(), current.clone())
            .with_identifier("listener-id");
        let saved = saved
            .iter()
            .map(|(key, value)| (key.clone(), value.to_snapshot()))
            .collect();
        crate::differ::diff_test(
            desired,
            &current,
            Some(&saved),
            Some(&ExplicitFieldsView { node: view.clone() }),
            None,
        )
    }

    #[test]
    fn pending_removal_view_top_level_pending_plans_removal() {
        let desired = Resource::new("example.Listener", "listener");
        let authored = build_from_resource(&desired);
        let current = HashMap::from([
            ("tags".to_string(), rule(80, Some("web"))),
            ("server_only".to_string(), rule(443, None)),
        ]);
        let pending = PendingRemovals::try_new([vec!["tags".to_string()]]).unwrap();
        assert!(matches!(
            pending_removal_view_diff(
                &desired,
                &current,
                &current,
                &ExplicitFieldsViewNode::new(&authored, None),
            ),
            crate::differ::Diff::NoChange(_)
        ));

        let view = ExplicitFieldsViewNode::new(&authored, Some(&pending));
        let diff = pending_removal_view_diff(&desired, &current, &current, &view);
        assert!(
            matches!(
                diff,
                crate::differ::Diff::Update { ref changed_attributes, .. }
                    if changed_attributes == &["tags".to_string()]
            ),
            "the pending top-level path must remain a removal target: {diff:?}"
        );
    }

    #[test]
    fn pending_removal_view_nested_struct_pending_plans_parent_update() {
        let desired = Resource::new("example.Listener", "listener")
            .with_attribute("settings", rule(80, None));
        let authored = build_from_resource(&desired);
        let current = HashMap::from([("settings".to_string(), rule(80, Some("web")))]);
        let pending =
            PendingRemovals::try_new([vec!["settings".to_string(), "description".to_string()]])
                .unwrap();
        let view = ExplicitFieldsViewNode::new(&authored, Some(&pending));
        let diff = pending_removal_view_diff(&desired, &current, &current, &view);
        assert!(
            matches!(
                diff,
                crate::differ::Diff::Update { ref changed_attributes, .. }
                    if changed_attributes == &["settings".to_string()]
            ),
            "the pending struct child must update its parent attribute: {diff:?}"
        );
    }

    #[test]
    fn pending_removal_view_creates_missing_intermediate_structs() {
        let desired = Resource::new("example.Listener", "listener");
        let pending_value = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "details".to_string(),
            rule(80, Some("web")),
        )])));
        let current = HashMap::from([("settings".to_string(), pending_value)]);
        let pending = PendingRemovals::try_new([vec![
            "settings".to_string(),
            "details".to_string(),
            "description".to_string(),
        ]])
        .unwrap();
        let view = ExplicitFieldsViewNode::new(&build_from_resource(&desired), Some(&pending));
        let expected: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "settings",
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "details".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String("web".into())),
                )]))),
            )]))),
        );
        assert_eq!(
            view,
            ExplicitFieldsViewNode::new(&build_from_resource(&expected), None)
        );
        let diff = pending_removal_view_diff(&desired, &current, &current, &view);
        assert!(matches!(
            diff,
            crate::differ::Diff::Update { ref changed_attributes, .. }
                if changed_attributes == &["settings".to_string()]
        ));
    }

    #[test]
    fn pending_removal_view_pending_gone_from_read_plans_no_change() {
        let desired = Resource::new("example.Listener", "listener")
            .with_attribute("settings", rule(80, None));
        let saved = HashMap::from([
            ("settings".to_string(), rule(80, Some("web"))),
            ("tags".to_string(), rule(443, None)),
        ]);
        let authored = build_from_resource(&desired);
        let pending = PendingRemovals::try_new([
            vec!["tags".to_string()],
            vec!["settings".to_string(), "description".to_string()],
        ])
        .unwrap();
        let view = ExplicitFieldsViewNode::new(&authored, Some(&pending));
        let current = desired.attributes.clone().into_iter().collect();
        let diff = pending_removal_view_diff(&desired, &current, &saved, &view);
        assert!(
            matches!(diff, crate::differ::Diff::NoChange(_)),
            "pending paths absent from the read must not retry stale saved values: {diff:?}"
        );
    }

    #[test]
    fn pending_removal_view_below_opaque_ancestor_preserves_behavior() {
        let desired = Resource::new("example.Listener", "listener")
            .with_attribute("settings", rule(80, None));
        let current = HashMap::from([("settings".to_string(), rule(80, Some("web")))]);
        let pending =
            PendingRemovals::try_new([vec!["settings".to_string(), "description".to_string()]])
                .unwrap();
        for opaque in [ExplicitFields::Leaf, ExplicitFields::Unrecorded] {
            let authored = ExplicitFields::Struct {
                children: HashMap::from([("settings".to_string(), opaque)]),
            };
            let original = ExplicitFieldsViewNode::new(&authored, None);
            let view = ExplicitFieldsViewNode::new(&authored, Some(&pending));
            assert_eq!(view.to_stored().explicit, authored);
            crate::assert_differ_eq!(
                pending_removal_view_diff(&desired, &current, &current, &view),
                pending_removal_view_diff(&desired, &current, &current, &original),
            );
        }
    }

    #[test]
    fn pending_removal_view_inside_list_struct_retries_whole_list() {
        let authored: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "rules",
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(IndexMap::from([("settings".to_string(), rule(80, None))])),
            )])),
        );
        let authored = build_from_resource(&authored);
        let pending = PendingRemovals::try_new([vec![
            "rules".to_string(),
            "settings".to_string(),
            "description".to_string(),
        ]])
        .unwrap();
        let view = ExplicitFieldsViewNode::new(&authored, Some(&pending));
        let ExplicitFieldsViewNode::Struct { children } = &view else {
            panic!("resource view");
        };
        assert!(matches!(
            children["rules"],
            ExplicitFieldsViewNode::WholeList { .. }
        ));
        assert_eq!(
            view.to_stored(),
            StoredExplicit {
                explicit: authored,
                pending_removals: Some(pending),
            }
        );
    }

    #[test]
    fn pending_removal_view_keeps_authored_shape_and_never_assigns_a_list_index() {
        let authored = ExplicitFields::Struct {
            children: HashMap::from([(
                "rules".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![
                        ExplicitFields::Leaf,
                        ExplicitFields::Struct {
                            children: HashMap::from([("port".to_string(), ExplicitFields::Leaf)]),
                        },
                    ],
                },
            )]),
        };
        let pending =
            PendingRemovals::try_new([vec!["rules".to_string(), "description".to_string()]])
                .unwrap();
        let view = ExplicitFieldsViewNode::new(&authored, Some(&pending));
        let ExplicitFieldsViewNode::Struct { children } = &view else {
            panic!("resource view");
        };
        assert!(matches!(
            children["rules"],
            ExplicitFieldsViewNode::WholeList { .. }
        ));
        assert_eq!(
            view.to_stored(),
            StoredExplicit {
                explicit: authored,
                pending_removals: Some(pending)
            }
        );
    }

    #[test]
    fn pending_removal_view_retries_the_inner_list_inside_an_authored_outer_element() {
        let inner = ExplicitFields::ListElements {
            elements: vec![ExplicitFields::Struct {
                children: HashMap::from([("port".to_string(), ExplicitFields::Leaf)]),
            }],
        };
        let authored = ExplicitFields::Struct {
            children: HashMap::from([(
                "listeners".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Struct {
                        children: HashMap::from([("rules".to_string(), inner)]),
                    }],
                },
            )]),
        };
        let pending = PendingRemovals::try_new([vec![
            "listeners".to_string(),
            "rules".to_string(),
            "description".to_string(),
        ]])
        .unwrap();
        let view = ExplicitFieldsViewNode::new(&authored, Some(&pending));
        let ExplicitFieldsViewNode::Struct { children } = &view else {
            panic!("resource view");
        };
        let ExplicitFieldsViewNode::ListElements { elements } = &children["listeners"] else {
            panic!("outer list must keep element display");
        };
        let ExplicitFieldsViewNode::Struct { children } = &elements[0] else {
            panic!("outer element view");
        };
        assert!(matches!(
            children["rules"],
            ExplicitFieldsViewNode::WholeList { .. }
        ));
        assert_eq!(
            view.to_stored(),
            StoredExplicit {
                explicit: authored,
                pending_removals: Some(pending)
            }
        );
    }

    #[test]
    fn carried_list_intersection_follows_paired_prior_elements_through_reorder_and_pending() {
        let authored: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![
                rule(80, None),
                rule(443, Some("old")),
            ])),
        );
        let prior_items = vec![rule(80, Some("default")), rule(443, Some("old"))];
        let fresh_items = vec![rule(443, Some("old")), rule(80, Some("default"))];
        for remove in [false, true] {
            let desired_items = vec![
                rule(443, if remove { None } else { Some("old") }),
                rule(80, Some("default")),
            ];
            let mut prior = StoredExplicit::from_authored(build_from_resource(&authored));
            let mut stored = prior_items.clone();
            for _ in 0..2 {
                prior = carried_items_explicit(
                    desired_items.clone(),
                    stored,
                    &prior,
                    fresh_items.clone(),
                );
                let ExplicitFields::ListElements { elements } = root_items_child(&prior) else {
                    panic!("uniquely paired elements must retain stored-index authoring");
                };
                assert_struct_keys(
                    &elements[0],
                    if remove {
                        &["port"]
                    } else {
                        &["port", "description"]
                    },
                );
                assert_struct_keys(&elements[1], &["port", "description"]);
                assert_eq!(
                    prior.pending_removals,
                    if remove {
                        pending_items(&[&["description"]])
                    } else {
                        None
                    }
                );
                stored = fresh_items.clone();
            }
        }
    }

    #[test]
    fn carried_duplicate_list_elements_intersect_the_deterministically_paired_prior() {
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".into(),
                ExplicitFields::ListElements {
                    elements: vec![
                        build_from_value(&rule(80, None)),
                        build_from_value(&rule(80, Some("default"))),
                    ],
                },
            )]),
        };
        let desired = vec![rule(80, Some("default")), rule(80, Some("default"))];
        for description in ["default", "different"] {
            let read = vec![rule(80, Some(description)), rule(80, Some(description))];
            let carried =
                carried_items_explicit(desired.clone(), read.clone(), &prior_explicit, read);
            let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
                panic!("expected stored-index authoring for duplicate elements");
            };
            assert_struct_keys(
                &elements[0],
                if description == "default" {
                    &["port", "description"]
                } else {
                    &["port"]
                },
            );
            assert_struct_keys(&elements[1], &["port", "description"]);
            assert!(carried.pending_removals.is_none());
        }
    }

    #[test]
    fn carried_legacy_list_intersects_config_only_element_fields() {
        let prior = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".into(),
                ExplicitFields::List {
                    element: Box::new(ExplicitFields::Struct {
                        children: HashMap::from([("port".into(), ExplicitFields::Leaf)]),
                    }),
                },
            )]),
        };
        for description in ["unapplied", "default"] {
            let carried = carried_items_explicit(
                vec![rule(80, Some("unapplied"))],
                vec![rule(80, Some("default"))],
                &prior,
                vec![rule(80, Some(description))],
            );
            let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
                panic!("expected stored-index authoring rebuilt from the legacy list");
            };
            assert_struct_keys(
                &elements[0],
                if description == "unapplied" {
                    &["port", "description"]
                } else {
                    &["port"]
                },
            );
            assert!(carried.pending_removals.is_none());
        }
    }

    #[test]
    fn carried_legacy_list_union_falls_back_for_a_pending_removal() {
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::List {
                    element: Box::new(ExplicitFields::Struct {
                        children: HashMap::from([
                            ("port".to_string(), ExplicitFields::Leaf),
                            ("description".to_string(), ExplicitFields::Leaf),
                        ]),
                    }),
                },
            )]),
        };
        let carried = carried_items_explicit(
            vec![rule(80, None), rule(443, None)],
            vec![rule(80, Some("web")), rule(443, None)],
            &prior_explicit,
            vec![rule(80, Some("web")), rule(443, None)],
        );

        assert_eq!(carried.pending_removals, pending_items(&[&["description"]]));
        assert!(matches!(
            root_items_child(&carried),
            ExplicitFields::ListElements { .. }
        ));
    }

    #[test]
    fn carried_legacy_list_union_mixed_list_without_removal_uses_the_rebuilt_record() {
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::List {
                    element: Box::new(ExplicitFields::Struct {
                        children: HashMap::from([
                            ("port".to_string(), ExplicitFields::Leaf),
                            ("description".to_string(), ExplicitFields::Leaf),
                        ]),
                    }),
                },
            )]),
        };
        let carried = carried_items_explicit(
            vec![rule(80, Some("web")), rule(443, None)],
            vec![rule(80, Some("web")), rule(443, None)],
            &prior_explicit,
            vec![rule(80, Some("web")), rule(443, None)],
        );

        assert!(carried.pending_removals.is_none());
        assert!(matches!(
            root_items_child(&carried),
            ExplicitFields::ListElements { .. }
        ));
    }

    #[test]
    fn carried_whole_element_removal_preserves_prior_authoring_record() {
        let authored_element = ExplicitFields::Struct {
            children: HashMap::from([
                ("port".to_string(), ExplicitFields::Leaf),
                ("description".to_string(), ExplicitFields::Leaf),
            ]),
        };
        let retained_element = ExplicitFields::Struct {
            children: HashMap::from([("port".to_string(), ExplicitFields::Leaf)]),
        };
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![authored_element.clone(), retained_element],
                },
            )]),
        };
        let prior_items = vec![rule(80, Some("web")), rule(443, None)];
        let carried = carried_items_explicit(
            vec![rule(443, None)],
            prior_items.clone(),
            &prior_explicit,
            prior_items,
        );

        assert!(carried.pending_removals.is_none());
        let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
            panic!("a uniquely paired whole-element removal must stay aligned");
        };
        assert_eq!(elements.len(), 2);
        assert_eq!(elements[0], authored_element);
    }

    #[test]
    fn carried_list_keeps_fresh_out_of_band_addition_visible() {
        let authored_element = ExplicitFields::Struct {
            children: HashMap::from([
                ("port".to_string(), ExplicitFields::Leaf),
                ("description".to_string(), ExplicitFields::Leaf),
            ]),
        };
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![authored_element, ExplicitFields::Unrecorded],
                },
            )]),
        };
        let authored = rule(80, Some("web"));
        let server_default = rule(443, None);
        let out_of_band = rule(8443, None);
        let carried = carried_items_explicit(
            vec![authored.clone()],
            vec![authored.clone(), server_default.clone()],
            &prior_explicit,
            vec![authored, server_default, out_of_band],
        );

        assert!(carried.pending_removals.is_none());
        let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
            panic!("a uniquely aligned carried list must remain element-aware");
        };
        assert_eq!(elements.len(), 3);
        assert_eq!(
            elements[1],
            ExplicitFields::Unrecorded,
            "a prior server-added element must remain hidden"
        );
        assert_eq!(
            elements[2],
            ExplicitFields::Leaf,
            "a fresh out-of-band addition must remain visible"
        );
    }

    #[test]
    fn carried_list_rebuilds_legacy_unrecorded_element_that_matches_desired() {
        let route_table_id = Value::Concrete(ConcreteValue::String("rtb-1".into()));
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Unrecorded],
                },
            )]),
        };
        let carried = carried_items_explicit(
            vec![route_table_id.clone()],
            vec![route_table_id.clone()],
            &prior_explicit,
            vec![route_table_id],
        );

        assert!(carried.pending_removals.is_none());
        let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
            panic!("a uniquely aligned carried list must remain element-aware");
        };
        assert_eq!(
            elements,
            &[ExplicitFields::Leaf],
            "a fresh element uniquely matched by concrete desired state must be rebuilt as authored"
        );
    }

    #[test]
    fn carried_scalar_element_removal_preserves_prior_leaf_record() {
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Leaf, ExplicitFields::Leaf],
                },
            )]),
        };
        let one = Value::Concrete(ConcreteValue::Int(1));
        let two = Value::Concrete(ConcreteValue::Int(2));
        let carried = carried_items_explicit(
            vec![two.clone()],
            vec![one.clone(), two.clone()],
            &prior_explicit,
            vec![one, two],
        );

        assert!(carried.pending_removals.is_none());
        let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
            panic!("a scalar whole-element removal must stay aligned");
        };
        assert_eq!(
            elements.as_slice(),
            &[ExplicitFields::Leaf, ExplicitFields::Leaf]
        );
    }

    #[test]
    fn carried_scalar_removal_without_prior_values_demotes_to_legacy_list() {
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Leaf, ExplicitFields::Leaf],
                },
            )]),
        };
        let one = Value::Concrete(ConcreteValue::Int(1));
        let two = Value::Concrete(ConcreteValue::Int(2));
        let resource: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(vec![two.clone()])),
        );
        let fresh_stored = HashMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![one, two])),
        )]);
        let carried = build_carried_from_resource_for_stored_values(
            &resource,
            &HashMap::new(),
            &prior_explicit,
            &fresh_stored,
            None,
        );

        assert!(carried.pending_removals.is_none());
        assert!(matches!(
            root_items_child(&carried),
            ExplicitFields::List { .. }
        ));
    }

    #[test]
    fn carried_list_without_prior_stored_mixed_list_without_removal_uses_rebuilt_record() {
        let desired_items = vec![rule(80, Some("web")), rule(443, None)];
        let resource: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Concrete(ConcreteValue::List(desired_items.clone())),
        );
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![
                        ExplicitFields::Struct {
                            children: HashMap::from([
                                ("port".to_string(), ExplicitFields::Leaf),
                                ("description".to_string(), ExplicitFields::Leaf),
                            ]),
                        },
                        ExplicitFields::Struct {
                            children: HashMap::from([("port".to_string(), ExplicitFields::Leaf)]),
                        },
                    ],
                },
            )]),
        };
        let fresh_stored = HashMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(desired_items)),
        )]);

        let carried = build_carried_from_resource_for_stored_values(
            &resource,
            &HashMap::new(),
            &prior_explicit,
            &fresh_stored,
            None,
        );

        assert!(carried.pending_removals.is_none());
        assert!(matches!(
            root_items_child(&carried),
            ExplicitFields::ListElements { .. }
        ));
    }

    #[test]
    fn carried_list_length_mismatch_mixed_list_without_removal_uses_rebuilt_record() {
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![
                        ExplicitFields::Struct {
                            children: HashMap::from([
                                ("port".to_string(), ExplicitFields::Leaf),
                                ("description".to_string(), ExplicitFields::Leaf),
                            ]),
                        },
                        ExplicitFields::Struct {
                            children: HashMap::from([("port".to_string(), ExplicitFields::Leaf)]),
                        },
                    ],
                },
            )]),
        };
        let carried = carried_items_explicit(
            vec![rule(80, Some("web")), rule(443, None)],
            vec![rule(999, None)],
            &prior_explicit,
            vec![rule(80, Some("web")), rule(443, None)],
        );

        assert!(carried.pending_removals.is_none());
        assert!(matches!(
            root_items_child(&carried),
            ExplicitFields::ListElements { .. }
        ));
    }

    #[test]
    fn carried_list_length_mismatch_keeps_every_pending_candidate() {
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Struct {
                        children: HashMap::from([
                            ("port".to_string(), ExplicitFields::Leaf),
                            ("description".to_string(), ExplicitFields::Leaf),
                        ]),
                    }],
                },
            )]),
        };
        let carried = carried_items_explicit(
            vec![rule(80, None)],
            vec![rule(999, None), rule(80, Some("web"))],
            &prior_explicit,
            vec![rule(80, Some("web"))],
        );

        assert_eq!(carried.pending_removals, pending_items(&[&["description"]]));
        assert!(matches!(
            root_items_child(&carried),
            ExplicitFields::ListElements { .. }
        ));
    }

    #[test]
    fn carried_ambiguous_elements_track_path_missing_from_any_desired_peer() {
        let with_provider_default = |mut value: Value| {
            let Value::Concrete(ConcreteValue::Map(fields)) = &mut value else {
                unreachable!("test rule is a map");
            };
            fields.insert(
                "provider_default".to_string(),
                Value::Concrete(ConcreteValue::String("filled".into())),
            );
            value
        };
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "items".to_string(),
                ExplicitFields::ListElements {
                    elements: vec![
                        ExplicitFields::Struct {
                            children: HashMap::from([
                                ("port".to_string(), ExplicitFields::Leaf),
                                ("description".to_string(), ExplicitFields::Leaf),
                            ]),
                        },
                        ExplicitFields::Struct {
                            children: HashMap::from([
                                ("port".to_string(), ExplicitFields::Leaf),
                                ("description".to_string(), ExplicitFields::Leaf),
                            ]),
                        },
                    ],
                },
            )]),
        };
        let carried = carried_items_explicit(
            vec![rule(80, None), rule(80, Some("b"))],
            vec![
                with_provider_default(rule(80, Some("a"))),
                with_provider_default(rule(80, Some("b"))),
            ],
            &prior_explicit,
            vec![
                with_provider_default(rule(80, Some("a"))),
                with_provider_default(rule(80, Some("b"))),
            ],
        );

        assert_eq!(
            serde_json::to_value(&carried.pending_removals).unwrap(),
            serde_json::json!([["items", "description"]])
        );
    }

    #[test]
    fn pending_paths_round_trip_empty_map_keys_without_losing_other_paths() {
        let pending = PendingPaths::try_new([
            vec!["labels".to_string(), String::new()],
            vec!["tags".to_string()],
        ])
        .unwrap();
        let encoded = serde_json::to_value(&pending).unwrap();
        assert_eq!(encoded, serde_json::json!([["labels", ""], ["tags"]]));
        assert_eq!(
            serde_json::from_value::<PendingPaths>(encoded).unwrap(),
            pending
        );
    }

    #[test]
    fn pending_removals_round_trip_as_paths_and_reject_empty_paths() {
        for json in [
            r#"[["rules","description"],["settings","rules","tag"]]"#,
            r#"[["labels",""],["tags"]]"#,
            r#"[[""]]"#,
        ] {
            let pending: PendingRemovals = serde_json::from_str(json).unwrap();
            assert_eq!(serde_json::to_string(&pending).unwrap(), json);
        }
        for invalid in ["[]", "[[]]", r#"[["tags"],[]]"#] {
            assert!(
                serde_json::from_str::<PendingRemovals>(invalid).is_err(),
                "{invalid}"
            );
        }
        assert!(
            serde_json::from_str::<ExplicitFields>(
                r#"{"kind":"whole-value","pending":[["description"]]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn combining_reader_views_unions_pending_paths() {
        let a = pending_prior(&[&["description"]]);
        let b = pending_prior(&[&["nested", "tag"]]);
        let merged = merge_views(
            ExplicitFieldsViewNode::new(&a.explicit, a.pending_removals.as_ref()),
            ExplicitFieldsViewNode::new(&b.explicit, b.pending_removals.as_ref()),
        )
        .to_stored();
        assert_eq!(
            serde_json::to_value(merged.pending_removals).unwrap(),
            serde_json::json!([["items", "description"], ["items", "nested", "tag"]])
        );
    }

    #[test]
    fn carried_whole_value_fallback_survives_refresh_until_values_converge() {
        use crate::schema::{
            CompiledAttributeSchema as AttributeSchema, CompiledStructField as StructField,
        };

        let prior_explicit = pending_prior(&[&["description"]]);
        let schema = ResourceSchema::new("example.Listener").attribute(
            AttributeSchema::optional(
                "items",
                AttributeType::list(AttributeType::struct_(
                    "Rule",
                    vec![
                        StructField::optional("port", AttributeType::int()).build(),
                        StructField::optional("description", AttributeType::string()).build(),
                        StructField::provider_populated("provider_status", AttributeType::string())
                            .build(),
                    ],
                )),
            )
            .build(),
        );
        let desired = vec![rule(80, None), rule(80, None)];
        let with_provider_status = |mut value: Value| {
            let Value::Concrete(ConcreteValue::Map(fields)) = &mut value else {
                unreachable!("test rule is a map");
            };
            fields.insert(
                "provider_status".to_string(),
                Value::Concrete(ConcreteValue::String("ready".into())),
            );
            value
        };
        let still_live = vec![
            with_provider_status(rule(80, Some("web"))),
            with_provider_status(rule(80, None)),
        ];
        let carried = carried_items_explicit_with_schema(
            desired.clone(),
            still_live.clone(),
            &prior_explicit,
            still_live.clone(),
            Some(&schema),
        );
        assert_eq!(carried.pending_removals, pending_items(&[&["description"]]));
        let expected = ExplicitFields::ListElements {
            elements: vec![build_from_value(&rule(80, None)); 2],
        };
        assert_eq!(root_items_child(&carried), &expected);

        let out_of_band = vec![
            with_provider_status(rule(80, None)),
            with_provider_status(rule(80, None)),
        ];
        let converged = carried_items_explicit_with_schema(
            desired,
            still_live,
            &carried,
            out_of_band,
            Some(&schema),
        );
        assert!(converged.pending_removals.is_none());
        assert_eq!(root_items_child(&converged), &expected);
    }

    #[test]
    fn carried_whole_value_clears_when_readded_path_has_unique_pairing() {
        let prior_explicit = pending_prior(&[&["description"]]);
        let desired = vec![rule(80, Some("web")), rule(443, None)];
        let carried =
            carried_items_explicit(desired.clone(), desired.clone(), &prior_explicit, desired);

        assert!(carried.pending_removals.is_none());
        let ExplicitFields::ListElements { elements } = root_items_child(&carried) else {
            panic!("a carried Leaf must narrow to configured element authoring");
        };
        assert_eq!(elements.len(), 2);
        assert_struct_keys(&elements[0], &["port", "description"]);
        assert_struct_keys(&elements[1], &["port"]);
    }

    #[test]
    fn variant_serializes_kebab_case() {
        let leaf_json = serde_json::to_string(&ExplicitFields::Leaf).unwrap();
        assert_eq!(leaf_json, r#"{"kind":"leaf"}"#);
    }

    #[test]
    fn build_from_value_scalar_is_leaf() {
        let v = Value::Concrete(ConcreteValue::String("x".into()));
        assert_eq!(build_from_value(&v), ExplicitFields::Leaf);
    }

    #[test]
    fn build_from_value_struct_collects_children() {
        let mut fields = IndexMap::new();
        fields.insert(
            "a".into(),
            Value::Concrete(ConcreteValue::String("x".into())),
        );
        fields.insert("b".into(), Value::Concrete(ConcreteValue::Int(1)));
        let v = Value::Concrete(ConcreteValue::Map(fields));
        let ExplicitFields::Struct { children } = build_from_value(&v) else {
            panic!("expected Struct");
        };
        assert_eq!(children.len(), 2);
        assert!(matches!(children["a"], ExplicitFields::Leaf));
        assert!(matches!(children["b"], ExplicitFields::Leaf));
    }

    #[test]
    fn build_from_value_emits_list_elements_for_every_concrete_list_shape() {
        assert_eq!(
            build_from_value(&Value::Concrete(ConcreteValue::List(Vec::new()))),
            ExplicitFields::ListElements {
                elements: Vec::new()
            }
        );

        let scalar_list = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Int(1)),
            Value::Concrete(ConcreteValue::String("two".into())),
        ]));
        assert_eq!(
            build_from_value(&scalar_list),
            ExplicitFields::ListElements {
                elements: vec![ExplicitFields::Leaf, ExplicitFields::Leaf]
            }
        );

        let mut e1 = IndexMap::new();
        e1.insert("a".into(), Value::Concrete(ConcreteValue::Int(1)));
        e1.insert("b".into(), Value::Concrete(ConcreteValue::Int(1)));
        let mut e2 = IndexMap::new();
        e2.insert("b".into(), Value::Concrete(ConcreteValue::Int(2)));
        e2.insert("c".into(), Value::Concrete(ConcreteValue::Int(2)));
        let heterogeneous_maps = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Map(e1)),
            Value::Concrete(ConcreteValue::Map(e2)),
        ]));
        let ExplicitFields::ListElements { elements } = build_from_value(&heterogeneous_maps)
        else {
            panic!("expected ListElements");
        };
        assert_eq!(elements.len(), 2);
        let ExplicitFields::Struct { children: first } = &elements[0] else {
            panic!("expected first Struct element");
        };
        let ExplicitFields::Struct { children: second } = &elements[1] else {
            panic!("expected second Struct element");
        };
        assert_eq!(first.len(), 2);
        assert!(first.contains_key("a"));
        assert!(first.contains_key("b"));
        assert_eq!(second.len(), 2);
        assert!(second.contains_key("b"));
        assert!(second.contains_key("c"));

        let nested = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::List(vec![Value::Concrete(ConcreteValue::Int(1))]),
        )]));
        assert_eq!(
            build_from_value(&nested),
            ExplicitFields::ListElements {
                elements: vec![ExplicitFields::ListElements {
                    elements: vec![ExplicitFields::Leaf]
                }]
            }
        );

        assert_eq!(
            build_from_value(&Value::Concrete(ConcreteValue::StringList(vec![
                "one".into(),
                "two".into(),
            ]))),
            ExplicitFields::Leaf
        );
        assert_eq!(
            build_from_value(&Value::Deferred(DeferredValue::Unknown(
                ApplyTimeUnknown::PendingReRead(crate::resource::PendingReRead::not_found()),
            ))),
            ExplicitFields::Leaf
        );
    }

    #[test]
    fn build_from_resource_records_all_resource_attributes() {
        let mut r = Resource::with_provider("aws", "s3.Bucket", "x", None);
        r.set_attr(
            "name".to_string(),
            Value::Concrete(ConcreteValue::String("hi".into())),
        );
        r.set_attr(
            "_internal".to_string(),
            Value::Concrete(ConcreteValue::String("skip".into())),
        );
        let ExplicitFields::Struct { children } = build_from_resource(&r) else {
            panic!("expected Struct at root");
        };
        assert!(children.contains_key("name"));
        assert!(children.contains_key("_internal"));
    }

    #[test]
    fn aligned_builder_pairs_same_order_and_reordered_by_stored_index() {
        let desired = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, None),
        ]));
        let same_order = build_attribute_explicit(
            desired.clone(),
            Some(Value::Concrete(ConcreteValue::List(vec![
                rule(80, Some("web")),
                rule(443, Some("provider-default")),
            ]))),
        );
        let ExplicitFields::ListElements { elements } = same_order else {
            panic!("expected aligned ListElements");
        };
        assert_struct_keys(&elements[0], &["port", "description"]);
        assert_struct_keys(&elements[1], &["port"]);

        let reordered = build_attribute_explicit(
            desired,
            Some(Value::Concrete(ConcreteValue::List(vec![
                rule(443, Some("provider-default")),
                rule(80, Some("web")),
            ]))),
        );
        let ExplicitFields::ListElements { elements } = reordered else {
            panic!("expected aligned ListElements");
        };
        assert_struct_keys(&elements[0], &["port"]);
        assert_struct_keys(&elements[1], &["port", "description"]);
    }

    #[test]
    fn aligned_builder_pairing_matches_schema_aware_differ_pairing() {
        use crate::schema::{
            PatternAttributeSchema as AttributeSchema, PatternAttributeType as AttributeType,
            PatternResourceSchema as ResourceSchema, PatternStructField as StructField,
        };

        let effect_type = AttributeType::enum_(
            crate::schema::TypeIdentity::bare("Effect"),
            Some(vec!["Allow".to_string()]),
            vec![("Allow".to_string(), "allow".to_string())],
            None,
            None,
        );
        let item_type = AttributeType::struct_(
            "Statement",
            vec![
                StructField::optional("effect", effect_type).build(),
                StructField::optional("description", AttributeType::string()).build(),
            ],
        );
        let validated_schema = ResourceSchema::new("example.Listener")
            .attribute(
                AttributeSchema::optional("items", AttributeType::unordered_list(item_type))
                    .build(),
            )
            .validate()
            .unwrap();
        let schema = validated_schema.as_schema();
        let desired_item = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            (
                "effect".to_string(),
                Value::Concrete(ConcreteValue::enum_identifier("allow")),
            ),
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("authored".into())),
            ),
        ])));
        let stored_item: SnapshotValue = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            (
                "effect".to_string(),
                Value::Concrete(ConcreteValue::String("Allow".into())),
            ),
            (
                "description".to_string(),
                Value::Concrete(ConcreteValue::String("provider".into())),
            ),
        ])));
        let desired = Value::Concrete(ConcreteValue::List(vec![desired_item]));
        let stored = Value::Concrete(ConcreteValue::List(vec![stored_item]));
        let resource: Resource =
            Resource::new("example.Listener", "listener").with_attribute("items", desired);
        let stored_attributes = std::collections::BTreeMap::from([("items".to_string(), stored)]);
        let mut schemas = crate::schema::SchemaRegistry::new();
        schemas.insert(&resource.id.provider, validated_schema.clone());
        let sent = crate::executor::AcceptedRequest::from_create_permit_for_test(
            &crate::test_utils::prepared_write::create_permit_with_schemas(&resource, &schemas),
        );
        let sent_desired = sent.sent_desired_attributes();

        let ExplicitFields::Struct { children } = build_from_resource_for_stored_values_after_send(
            &resource,
            None,
            &stored_attributes,
            &sent_desired,
            Some(schema),
            &crate::differ::exact_comparison_context_for_tests(),
        )
        .explicit
        else {
            panic!("expected resource-root Struct");
        };
        let ExplicitFields::ListElements { elements } = &children["items"] else {
            panic!("expected stored-index-aligned ListElements");
        };
        let Value::Concrete(ConcreteValue::List(desired_items)) = &resource.attributes["items"]
        else {
            panic!("expected desired list");
        };
        let Value::Concrete(ConcreteValue::List(stored_items)) = &stored_attributes["items"] else {
            panic!("expected stored list");
        };
        let list_type = &schema.attributes["items"].attr_type;
        let item_type = list_element_type(Some(list_type), &schema.defs);
        let differ_pairs = pair_list_elements(desired_items, stored_items, item_type, &schema.defs);
        let writeback_paired_indices: Vec<usize> = elements
            .iter()
            .enumerate()
            .filter_map(|(index, element)| {
                (!matches!(element, ExplicitFields::Unrecorded)).then_some(index)
            })
            .collect();
        assert_eq!(differ_pairs, vec![Some(0)]);
        assert_eq!(writeback_paired_indices, vec![0]);
        assert_struct_keys(&elements[0], &["effect", "description"]);
    }

    #[test]
    fn aligned_builder_handles_extra_missing_zero_score_and_duplicate_elements() {
        let desired = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, None),
        ]));
        let extra = build_attribute_explicit(
            desired.clone(),
            Some(Value::Concrete(ConcreteValue::List(vec![
                rule(443, Some("provider-default")),
                rule(22, Some("provider-added")),
                rule(80, Some("web")),
            ]))),
        );
        let ExplicitFields::ListElements { elements } = extra else {
            panic!("expected aligned ListElements");
        };
        assert_eq!(elements.len(), 3);
        assert_struct_keys(&elements[0], &["port"]);
        assert_eq!(elements[1], ExplicitFields::Unrecorded);
        assert_struct_keys(&elements[2], &["port", "description"]);

        let missing = build_attribute_explicit(
            desired,
            Some(Value::Concrete(ConcreteValue::List(vec![rule(
                443,
                Some("provider-default"),
            )]))),
        );
        let ExplicitFields::List { element } = missing else {
            panic!("an unpaired sent element must use the legacy list union");
        };
        assert_struct_keys(&element, &["port", "description"]);

        let no_match = build_attribute_explicit(
            Value::Concrete(ConcreteValue::List(vec![rule(80, None)])),
            Some(Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(IndexMap::from([(
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("unrelated".into())),
                )])),
            )]))),
        );
        let ExplicitFields::List { element } = no_match else {
            panic!("a wholly unpaired sent list must use the legacy list union");
        };
        assert_struct_keys(&element, &["port"]);

        let duplicate = build_attribute_explicit(
            Value::Concrete(ConcreteValue::List(vec![
                rule(80, Some("web")),
                rule(80, Some("web")),
            ])),
            Some(Value::Concrete(ConcreteValue::List(vec![
                rule(80, Some("web")),
                rule(80, Some("web")),
            ]))),
        );
        let ExplicitFields::ListElements { elements } = duplicate else {
            panic!("expected aligned ListElements");
        };
        assert_struct_keys(&elements[0], &["port", "description"]);
        assert_struct_keys(&elements[1], &["port", "description"]);
    }

    #[test]
    fn sent_list_with_any_unpaired_desired_element_keeps_all_stored_elements_visible() {
        let desired = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, None),
        ]));
        let stored = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "name".to_string(),
                Value::Concrete(ConcreteValue::String("provider-value".into())),
            )]))),
        ]));

        let explicit = build_attribute_explicit(desired, Some(stored));
        let ExplicitFields::List { element } = explicit else {
            panic!("one unpaired sent element must invalidate per-element attribution");
        };
        assert_struct_keys(&element, &["port", "description"]);
    }

    #[test]
    fn aligned_builder_empty_desired_list_records_unrecorded_for_every_stored_element() {
        let aligned = build_attribute_explicit(
            Value::Concrete(ConcreteValue::List(Vec::new())),
            Some(Value::Concrete(ConcreteValue::List(vec![
                rule(80, Some("provider-default")),
                rule(443, Some("provider-default")),
            ]))),
        );

        assert_eq!(
            aligned,
            ExplicitFields::ListElements {
                elements: vec![ExplicitFields::Unrecorded, ExplicitFields::Unrecorded],
            }
        );
    }

    #[test]
    fn read_builder_deferred_unknown_desired_value_is_leaf() {
        let resource: Resource = Resource::new("example.Listener", "listener").with_attribute(
            "items",
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
        );
        // Unknown desired values cannot produce an accepted write.
        assert!(crate::test_utils::prepared_write::try_create_permit(&resource).is_err());
        let stored = BTreeMap::from([(
            "items".to_string(),
            Value::Concrete(ConcreteValue::List(vec![rule(
                80,
                Some("provider-default"),
            )])),
        )]);
        let ExplicitFields::Struct { children } = build_from_read_resource_for_stored_values(
            &resource,
            &stored,
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        ) else {
            panic!("expected resource-root Struct");
        };
        assert_eq!(children["items"], ExplicitFields::Leaf);
    }

    #[test]
    fn aligned_builder_recurses_into_nested_lists_and_falls_back_to_legacy_union() {
        let nested_desired = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(IndexMap::from([
                ("id".to_string(), Value::Concrete(ConcreteValue::Int(1))),
                (
                    "nested".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![
                        rule(80, Some("web")),
                        rule(443, None),
                    ])),
                ),
            ])),
        )]));
        let nested_stored = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(IndexMap::from([
                ("id".to_string(), Value::Concrete(ConcreteValue::Int(1))),
                (
                    "nested".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![
                        rule(443, Some("provider-default")),
                        rule(80, Some("web")),
                    ])),
                ),
            ])),
        )]));
        let nested = build_attribute_explicit(nested_desired, Some(nested_stored));
        let ExplicitFields::ListElements { elements } = nested else {
            panic!("expected outer ListElements");
        };
        let ExplicitFields::Struct { children } = &elements[0] else {
            panic!("expected outer Struct");
        };
        let ExplicitFields::ListElements {
            elements: inner_elements,
        } = &children["nested"]
        else {
            panic!("expected nested ListElements");
        };
        assert_struct_keys(&inner_elements[0], &["port"]);
        assert_struct_keys(&inner_elements[1], &["port", "description"]);

        for stored in [
            None,
            Some(Value::Concrete(ConcreteValue::String(
                "shape-mismatch".into(),
            ))),
        ] {
            let fallback = build_attribute_explicit(
                Value::Concrete(ConcreteValue::List(vec![
                    rule(80, Some("web")),
                    rule(443, None),
                ])),
                stored,
            );
            let ExplicitFields::List { element } = fallback else {
                panic!("missing or mismatched stored list must use legacy List");
            };
            assert_struct_keys(&element, &["port", "description"]);
        }

        let nested_fallback = build_attribute_explicit(
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(IndexMap::from([(
                    "nested".to_string(),
                    Value::Concrete(ConcreteValue::List(vec![rule(80, None)])),
                )])),
            )])),
            None,
        );
        let ExplicitFields::List { element } = nested_fallback else {
            panic!("expected conservative outer List");
        };
        let ExplicitFields::Struct { children } = &*element else {
            panic!("expected conservative element Struct");
        };
        assert!(matches!(children["nested"], ExplicitFields::List { .. }));
    }

    #[test]
    fn merge_struct_into_struct_unions_keys() {
        let a = ExplicitFields::Struct {
            children: HashMap::from([("a".into(), ExplicitFields::Leaf)]),
        };
        let b = ExplicitFields::Struct {
            children: HashMap::from([("b".into(), ExplicitFields::Leaf)]),
        };
        let ExplicitFields::Struct { children } = merge(a, b) else {
            panic!("expected Struct");
        };
        assert_eq!(children.len(), 2);
    }

    #[test]
    fn merge_leaf_with_struct_yields_struct() {
        let a = ExplicitFields::Leaf;
        let b = ExplicitFields::Struct {
            children: HashMap::from([("a".into(), ExplicitFields::Leaf)]),
        };
        assert!(matches!(merge(a, b), ExplicitFields::Struct { .. }));
    }

    #[test]
    fn merge_reduces_every_list_elements_combination_to_legacy_union() {
        let fields = |keys: &[&str]| ExplicitFields::Struct {
            children: keys
                .iter()
                .map(|key| ((*key).to_string(), ExplicitFields::Leaf))
                .collect(),
        };
        let list = |keys: &[&str]| ExplicitFields::List {
            element: Box::new(fields(keys)),
        };
        let elements = ExplicitFields::ListElements {
            elements: vec![fields(&["a"]), fields(&["b"])],
        };
        let cases = vec![
            (
                ExplicitFields::ListElements {
                    elements: vec![fields(&["c"])],
                },
                list(&["a", "b", "c"]),
            ),
            (list(&["d"]), list(&["a", "b", "d"])),
            (ExplicitFields::Leaf, list(&["a", "b"])),
            (ExplicitFields::Unrecorded, list(&["a", "b"])),
            (fields(&["malformed"]), list(&["a", "b"])),
        ];

        for (other, expected) in cases {
            let left = merge(elements.clone(), other.clone());
            let right = merge(other, elements.clone());
            assert_eq!(left, expected);
            assert_eq!(right, expected);
            assert!(!matches!(left, ExplicitFields::ListElements { .. }));
            assert!(!matches!(right, ExplicitFields::ListElements { .. }));
        }
    }

    #[test]
    fn merge_can_preserve_list_elements_in_an_unmatched_nested_struct_child() {
        let nested = ExplicitFields::ListElements {
            elements: vec![ExplicitFields::Struct {
                children: HashMap::from([("id".to_string(), ExplicitFields::Leaf)]),
            }],
        };
        let merged = merge(
            ExplicitFields::Struct {
                children: HashMap::from([("a".to_string(), nested.clone())]),
            },
            ExplicitFields::Struct {
                children: HashMap::from([("b".to_string(), ExplicitFields::Leaf)]),
            },
        );

        let ExplicitFields::Struct { children } = merged else {
            panic!("expected root Struct");
        };
        assert_eq!(children["a"], nested);
    }

    #[test]
    fn demote_list_elements_to_union_recursively_removes_root_and_nested_vectors() {
        let aligned = ExplicitFields::ListElements {
            elements: vec![
                ExplicitFields::Struct {
                    children: HashMap::from([
                        ("id".to_string(), ExplicitFields::Leaf),
                        (
                            "nested".to_string(),
                            ExplicitFields::ListElements {
                                elements: vec![ExplicitFields::Struct {
                                    children: HashMap::from([(
                                        "value".to_string(),
                                        ExplicitFields::Leaf,
                                    )]),
                                }],
                            },
                        ),
                    ]),
                },
                ExplicitFields::Unrecorded,
            ],
        };

        let demoted = demote_list_elements_to_union(&aligned);
        let ExplicitFields::List { element } = demoted else {
            panic!("expected root legacy List");
        };
        let ExplicitFields::Struct { children } = &*element else {
            panic!("expected unioned Struct element");
        };
        assert!(matches!(children["nested"], ExplicitFields::List { .. }));

        fn contains_list_elements(explicit: &ExplicitFields) -> bool {
            match explicit {
                ExplicitFields::ListElements { .. } => true,
                ExplicitFields::Struct { children } => {
                    children.values().any(contains_list_elements)
                }
                ExplicitFields::List { element } => contains_list_elements(element),
                ExplicitFields::Leaf | ExplicitFields::Unrecorded => false,
            }
        }
        assert!(!contains_list_elements(element.as_ref()));
    }

    #[test]
    fn project_struct_drops_unauthored_field() {
        let mut fields = IndexMap::new();
        fields.insert(
            "authored".into(),
            Value::Concrete(ConcreteValue::String("keep".into())),
        );
        fields.insert(
            "server_default".into(),
            Value::Concrete(ConcreteValue::String("drop".into())),
        );
        let value = Value::Concrete(ConcreteValue::Map(fields));
        let explicit = ExplicitFields::Struct {
            children: HashMap::from([("authored".into(), ExplicitFields::Leaf)]),
        };
        let Value::Concrete(ConcreteValue::Map(projected)) = project(value, &explicit) else {
            panic!("expected Map");
        };
        assert_eq!(projected.len(), 1);
        assert!(projected.contains_key("authored"));
        assert!(!projected.contains_key("server_default"));
    }

    #[test]
    fn project_unrecorded_keeps_whole_value() {
        // carina#3280: `Unrecorded` at a recursive `project` position
        // is treated like `Leaf` — the whole value is kept. Top-level
        // `project_attributes` exercises the same semantic for the
        // full attribute map; this direct unit test pins the recursive
        // behaviour so a future refactor of `project` cannot regress
        // it via the `Leaf | Unrecorded` arm consolidation.
        let mut fields = IndexMap::new();
        fields.insert("any".into(), Value::Concrete(ConcreteValue::Int(1)));
        let value = Value::Concrete(ConcreteValue::Map(fields));
        let result = project(value.clone(), &ExplicitFields::Unrecorded);
        crate::assert_differ_eq!(result, value);
    }

    #[test]
    fn unrecorded_round_trips_via_serde() {
        // carina#3280: `Unrecorded` must serialize as
        // `{"kind":"unrecorded"}` (kebab-case via
        // `rename_all = "kebab-case"`, no inner fields) and round-trip
        // back to the same variant. The fixture
        // `empty_explicit_children_no_changes/carina.state.json`
        // depends on this spelling.
        let e = ExplicitFields::Unrecorded;
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, r#"{"kind":"unrecorded"}"#);
        let back: ExplicitFields = serde_json::from_str(&json).unwrap();
        assert_eq!(e, back);
    }

    #[test]
    fn project_leaf_keeps_whole_value() {
        let mut fields = IndexMap::new();
        fields.insert("any".into(), Value::Concrete(ConcreteValue::Int(1)));
        let value = Value::Concrete(ConcreteValue::Map(fields));
        let result = project(value.clone(), &ExplicitFields::Leaf);
        crate::assert_differ_eq!(result, value);
    }

    #[test]
    fn project_is_idempotent() {
        let mut fields = IndexMap::new();
        fields.insert("a".into(), Value::Concrete(ConcreteValue::Int(1)));
        fields.insert("b".into(), Value::Concrete(ConcreteValue::Int(2)));
        let value = Value::Concrete(ConcreteValue::Map(fields));
        let explicit = ExplicitFields::Struct {
            children: HashMap::from([("a".into(), ExplicitFields::Leaf)]),
        };
        let once = project(value, &explicit);
        let twice = project(once.clone(), &explicit);
        crate::assert_differ_eq!(once, twice);
    }

    #[test]
    fn project_list_recurses_into_each_element() {
        let mut e1 = IndexMap::new();
        e1.insert("authored".into(), Value::Concrete(ConcreteValue::Int(1)));
        e1.insert("server".into(), Value::Concrete(ConcreteValue::Int(2)));
        let mut e2 = IndexMap::new();
        e2.insert("authored".into(), Value::Concrete(ConcreteValue::Int(3)));
        e2.insert("server".into(), Value::Concrete(ConcreteValue::Int(4)));
        let value = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Map(e1)),
            Value::Concrete(ConcreteValue::Map(e2)),
        ]));
        let explicit = ExplicitFields::List {
            element: Box::new(ExplicitFields::Struct {
                children: HashMap::from([("authored".into(), ExplicitFields::Leaf)]),
            }),
        };
        let Value::Concrete(ConcreteValue::List(items)) = project(value, &explicit) else {
            panic!("expected List");
        };
        assert_eq!(items.len(), 2);
        for item in &items {
            let Value::Concrete(ConcreteValue::Map(fields)) = item else {
                panic!("expected Map element");
            };
            assert_eq!(fields.len(), 1);
            assert!(fields.contains_key("authored"));
        }
    }

    #[test]
    fn project_legacy_list_applies_one_union_to_every_item() {
        let item = |sentinel: &str| {
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                (
                    "sentinel".to_string(),
                    Value::Concrete(ConcreteValue::String(sentinel.to_string().into())),
                ),
                (
                    "authored_a".to_string(),
                    Value::Concrete(ConcreteValue::Int(1)),
                ),
                (
                    "authored_b".to_string(),
                    Value::Concrete(ConcreteValue::Int(2)),
                ),
                ("server".to_string(), Value::Concrete(ConcreteValue::Int(3))),
            ])))
        };
        let value = Value::Concrete(ConcreteValue::List(vec![
            item("third"),
            item("first"),
            item("second"),
        ]));
        let union = ExplicitFields::Struct {
            children: HashMap::from([
                ("sentinel".to_string(), ExplicitFields::Leaf),
                ("authored_a".to_string(), ExplicitFields::Leaf),
                ("authored_b".to_string(), ExplicitFields::Leaf),
            ]),
        };
        let legacy = ExplicitFields::List {
            element: Box::new(union),
        };
        let legacy_projected = project(value.clone(), &legacy);
        let crate::resource::Value::Concrete(crate::resource::ConcreteValue::List(items)) =
            legacy_projected
        else {
            panic!("expected projected list");
        };
        assert_eq!(items.len(), 3);
        let sentinels: Vec<&str> = items
            .iter()
            .map(|item| {
                let crate::resource::Value::Concrete(crate::resource::ConcreteValue::Map(fields)) =
                    item
                else {
                    panic!("expected projected map");
                };
                assert_eq!(fields.len(), 3);
                assert!(!fields.contains_key("server"));
                let Some(crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(
                    sentinel,
                ))) = fields.get("sentinel")
                else {
                    panic!("expected sentinel string");
                };
                sentinel.expose_plaintext()
            })
            .collect();
        assert_eq!(sentinels, vec!["third", "first", "second"]);
    }

    fn union_projection_item(identity: &str, include_server: bool) -> Value {
        let mut fields = IndexMap::from([
            (
                "identity".to_string(),
                Value::Concrete(ConcreteValue::String(identity.to_string().into())),
            ),
            (
                "authored_a".to_string(),
                Value::Concrete(ConcreteValue::Int(1)),
            ),
            (
                "authored_b".to_string(),
                Value::Concrete(ConcreteValue::Int(2)),
            ),
        ]);
        if include_server {
            fields.insert("server".to_string(), Value::Concrete(ConcreteValue::Int(3)));
        }
        Value::Concrete(ConcreteValue::Map(fields))
    }

    fn union_projection_element(authored_field: &str) -> ExplicitFields {
        ExplicitFields::Struct {
            children: HashMap::from([
                ("identity".to_string(), ExplicitFields::Leaf),
                (authored_field.to_string(), ExplicitFields::Leaf),
            ]),
        }
    }

    fn assert_union_projection_authoring(authoring: &ProjectedAuthoring) {
        let ProjectedAuthoring::Struct { children } = authoring else {
            panic!("the projected element must carry the unioned struct authoring");
        };
        assert_eq!(children.len(), 3);
        assert!(children.contains_key("identity"));
        assert!(children.contains_key("authored_a"));
        assert!(children.contains_key("authored_b"));
    }

    #[test]
    fn newly_authored_list_uses_legacy_union_without_stored_alignment() {
        let desired = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                (
                    "identity".into(),
                    Value::Concrete(ConcreteValue::String("first".into())),
                ),
                ("authored_a".into(), Value::Concrete(ConcreteValue::Int(1))),
            ]))),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                (
                    "identity".into(),
                    Value::Concrete(ConcreteValue::String("second".into())),
                ),
                ("authored_b".into(), Value::Concrete(ConcreteValue::Int(2))),
            ]))),
        ]));
        let current = Value::Concrete(ConcreteValue::List(vec![
            union_projection_item("second", true),
            union_projection_item("first", true),
        ]));
        let expected = Value::Concrete(ConcreteValue::List(vec![
            union_projection_item("second", false),
            union_projection_item("first", false),
        ]));
        let desired = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "items".into(),
            desired,
        )])));
        let current = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "items".into(),
            current,
        )])));
        let expected = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "items".into(),
            expected,
        )])));
        let projected = project_value(
            current.to_snapshot(),
            Some(&current.to_snapshot()),
            ProjectionDesiredValue::Present(&desired.to_snapshot(), "config".into()),
            &ExplicitFieldsViewNode::Struct {
                children: HashMap::new(),
            },
            None,
            empty_defs_for_schema_walks(),
            &crate::differ::exact_comparison_context_for_tests(),
        );
        crate::assert_differ_eq!(projected.value, expected.to_snapshot());
        let ProjectedAuthoring::Struct { children } = projected.authoring else {
            panic!("expected struct authoring");
        };
        let ProjectedAuthoring::LegacyList { element } = &children["items"] else {
            panic!("desired list positions must never become stored alignment");
        };
        assert_union_projection_authoring(element);
    }

    #[test]
    fn newly_authored_legacy_rule_authoring_matches_projected_values() {
        let current = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, Some("tls")),
        ]));
        let desired = current.to_snapshot();
        let stored = Value::Concrete(ConcreteValue::List(vec![rule(80, None), rule(443, None)]))
            .to_snapshot();
        let element = ExplicitFieldsViewNode::Struct {
            children: HashMap::from([("port".into(), ExplicitFieldsViewNode::Leaf)]),
        };
        let legacy = ExplicitFieldsViewNode::List {
            element: Box::new(element.clone()),
        };
        let unaligned = ExplicitFieldsViewNode::ListElements {
            elements: vec![element],
        };

        for (explicit, stored) in [
            (&legacy, Some(&stored)),
            (&unaligned, Some(&stored)),
            (&unaligned, None),
        ] {
            let projected = project_value(
                current.to_snapshot(),
                stored,
                ProjectionDesiredValue::Present(&desired, "rules".into()),
                explicit,
                None,
                empty_defs_for_schema_walks(),
                &crate::differ::exact_comparison_context_for_tests(),
            );
            crate::assert_differ_eq!(projected.value, desired);
            let ProjectedAuthoring::LegacyList { element } = projected.authoring else {
                panic!("fallback must use a single legacy union");
            };
            let ProjectedAuthoring::Struct { children } = element.as_ref() else {
                panic!("expected rule struct authoring");
            };
            assert_eq!(children.len(), 2);
            assert!(children.contains_key("port"));
            assert!(children.contains_key("description"));
        }
    }

    #[test]
    fn opaque_prior_expression_list_keeps_current_description() {
        let current = Value::Concrete(ConcreteValue::List(vec![
            rule(80, None),
            rule(443, Some("provider description")),
        ]));
        let desired = Value::Concrete(ConcreteValue::List(vec![
            rule(80, None),
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
        ]));
        let explicit = ExplicitFields::ListElements {
            elements: vec![ExplicitFields::Unrecorded, ExplicitFields::Unrecorded],
        };

        crate::assert_differ_eq!(
            project_against_stored(current.clone(), current.clone(), desired, &explicit),
            current
        );
    }

    #[test]
    fn expression_list_keeps_stored_and_nested_aligned_authoring() {
        let nested = Value::Concrete(ConcreteValue::List(vec![
            rule(8080, None),
            rule(8443, None),
        ]));
        let current = Value::Concrete(ConcreteValue::List(vec![
            Value::Concrete(ConcreteValue::Map(IndexMap::from([
                ("port".into(), Value::Concrete(ConcreteValue::Int(80))),
                ("nested".into(), nested),
            ]))),
            rule(443, None),
        ]))
        .to_snapshot();
        let desired = Value::Concrete(ConcreteValue::List(vec![
            rule(80, None),
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
        ]))
        .to_snapshot();
        let port = ExplicitFieldsViewNode::Struct {
            children: HashMap::from([("port".into(), ExplicitFieldsViewNode::Leaf)]),
        };
        let explicit = ExplicitFieldsViewNode::ListElements {
            elements: vec![
                ExplicitFieldsViewNode::Struct {
                    children: HashMap::from([
                        ("port".into(), ExplicitFieldsViewNode::Leaf),
                        (
                            "nested".into(),
                            ExplicitFieldsViewNode::ListElements {
                                elements: vec![port.clone(), ExplicitFieldsViewNode::Unrecorded],
                            },
                        ),
                    ]),
                },
                port,
            ],
        };

        let projected = project_value(
            current.clone(),
            Some(&current),
            ProjectionDesiredValue::Present(&desired, "rules".into()),
            &explicit,
            None,
            empty_defs_for_schema_walks(),
            &crate::differ::exact_comparison_context_for_tests(),
        );
        crate::assert_differ_eq!(projected.value, current);
        let ProjectedAuthoring::AlignedList { elements } = projected.authoring else {
            panic!("expressions must preserve stored element alignment");
        };
        assert_eq!(elements.len(), 2);
        let ProjectedAuthoring::Struct { children } = &elements[0] else {
            panic!("expected struct")
        };
        assert!(
            matches!(&children["nested"], ProjectedAuthoring::AlignedList { elements } if elements.len() == 2)
        );
    }

    #[test]
    fn widening_preserves_nested_list_element_records() {
        let port = ExplicitFieldsViewNode::Struct {
            children: HashMap::from([("port".into(), ExplicitFieldsViewNode::Leaf)]),
        };
        let prior = ExplicitFieldsViewNode::ListElements {
            elements: vec![port, ExplicitFieldsViewNode::Unrecorded],
        };
        let widened_port = ExplicitFieldsViewNode::Struct {
            children: HashMap::from([
                ("port".into(), ExplicitFieldsViewNode::Leaf),
                ("description".into(), ExplicitFieldsViewNode::Leaf),
            ]),
        };
        let desired = ExplicitFieldsViewNode::List {
            element: Box::new(widened_port.clone()),
        };

        assert_eq!(
            widen_authoring(Some(&prior), Some(desired))
                .unwrap()
                .into_owned(),
            ExplicitFieldsViewNode::ListElements {
                elements: vec![widened_port, ExplicitFieldsViewNode::Unrecorded]
            }
        );
        for desired in [
            ExplicitFieldsViewNode::Leaf,
            ExplicitFieldsViewNode::Struct {
                children: HashMap::new(),
            },
        ] {
            assert_eq!(
                widen_authoring(Some(&prior), Some(desired))
                    .unwrap()
                    .into_owned(),
                prior
            );
        }
    }

    #[test]
    fn paired_rule_descriptions_keep_element_authoring_separate() {
        let desired = Value::Concrete(ConcreteValue::List(vec![
            rule(80, None),
            rule(443, Some("x")),
        ]))
        .to_snapshot();
        let stored = Value::Concrete(ConcreteValue::List(vec![rule(80, None), rule(443, None)]))
            .to_snapshot();
        let element = ExplicitFieldsViewNode::Struct {
            children: HashMap::from([("port".into(), ExplicitFieldsViewNode::Leaf)]),
        };
        let explicit = ExplicitFieldsViewNode::ListElements {
            elements: vec![element.clone(), element],
        };

        for extra in [false, true] {
            let mut current = vec![rule(80, Some("provider default")), rule(443, Some("x"))];
            let mut expected = vec![rule(80, None), rule(443, Some("x"))];
            if extra {
                current.push(rule(8080, Some("out of band")));
                expected.push(rule(8080, None));
            }
            let current = Value::Concrete(ConcreteValue::List(current)).to_snapshot();
            let expected = Value::Concrete(ConcreteValue::List(expected)).to_snapshot();
            let projected = project_value(
                current,
                Some(&stored),
                ProjectionDesiredValue::Present(&desired, "rules".into()),
                &explicit,
                None,
                empty_defs_for_schema_walks(),
                &crate::differ::exact_comparison_context_for_tests(),
            );
            crate::assert_differ_eq!(projected.value, expected);
            let ProjectedAuthoring::AlignedList { elements } = projected.authoring else {
                panic!("expected aligned list")
            };
            for (index, element) in elements.iter().enumerate() {
                let ProjectedAuthoring::Struct { children } = element else {
                    panic!("expected struct")
                };
                assert_eq!(children.contains_key("description"), index == 1);
            }
        }
    }

    #[test]
    fn opaque_prior_authoring_is_never_narrowed_by_desired() {
        let item = rule(80, None).to_snapshot();
        let desired = Value::Concrete(ConcreteValue::List(vec![rule(80, None)])).to_snapshot();
        for prior in [
            ExplicitFieldsViewNode::Leaf,
            ExplicitFieldsViewNode::Unrecorded,
            ExplicitFieldsViewNode::WholeList {
                authored: Box::new(ExplicitFields::Leaf),
                pending: PendingPaths::try_new([vec!["description".into()]]).unwrap(),
            },
        ] {
            let prior_children = HashMap::from([("rule".into(), prior.clone())]);
            let child = ProjectionChildren {
                prior: &prior_children,
            }
            .effective_child(
                "rule",
                &ProjectionDesiredValue::Present(&item, "rule".into()),
            )
            .unwrap()
            .into_owned();
            assert_eq!(child, prior);
            let element = ProjectionList {
                prior_element: &prior,
            }
            .effective_element(&ProjectionDesiredValue::Present(&desired, "rules".into()));
            assert_eq!(element.0, prior);
        }
    }

    #[test]
    fn newly_authored_legacy_rule_union_uses_concrete_siblings_of_expressions() {
        let current = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, Some("tls")),
        ]));
        let desired = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
        ]));
        let element = ExplicitFields::Struct {
            children: HashMap::from([("port".into(), ExplicitFields::Leaf)]),
        };
        let explicit = ExplicitFields::ListElements {
            elements: vec![element.clone(), element],
        };

        crate::assert_differ_eq!(
            project_against_stored(current.clone(), current.clone(), desired, &explicit),
            current
        );
    }

    #[test]
    fn newly_authored_legacy_rules_merge_nested_struct_fields() {
        let nested = |rule| {
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::Map(IndexMap::from([("settings".into(), rule)])),
            )]))
        };
        let current = nested(rule(80, Some("web")));
        let stored = nested(rule(80, None));
        let explicit = ExplicitFields::List {
            element: Box::new(ExplicitFields::Struct {
                children: HashMap::from([(
                    "settings".into(),
                    ExplicitFields::Struct {
                        children: HashMap::from([("port".into(), ExplicitFields::Leaf)]),
                    },
                )]),
            }),
        };

        crate::assert_differ_eq!(
            project_against_stored(current.clone(), stored, current.clone(), &explicit),
            current
        );
    }

    #[test]
    fn newly_authored_map_expression_keeps_whole_current_value_conservatively() {
        // An unknown desired map has no trustworthy key set, so retain the whole current value.
        let current = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "new_map".into(),
            rule(80, Some("web")),
        )])));
        let desired = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "new_map".into(),
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            ))),
        )])))
        .to_snapshot();
        let explicit = ExplicitFieldsViewNode::Struct {
            children: HashMap::new(),
        };
        let ProjectionNode::Struct(children) = ProjectionNode::from(&explicit) else {
            unreachable!()
        };
        let desired_child = ProjectionDesiredValue::Present(&desired, "config".into()).child(
            "new_map",
            None,
            empty_defs_for_schema_walks(),
        );
        assert!(matches!(
            children
                .effective_child("new_map", &desired_child)
                .as_deref(),
            Some(ExplicitFieldsViewNode::Leaf)
        ));
        let projected = project_value(
            current.to_snapshot(),
            None,
            ProjectionDesiredValue::Present(&desired, "config".into()),
            &explicit,
            None,
            empty_defs_for_schema_walks(),
            &crate::differ::exact_comparison_context_for_tests(),
        );
        crate::assert_differ_eq!(projected.value, current.to_snapshot());
        let ProjectedAuthoring::Struct { children } = projected.authoring else {
            panic!("expected struct authoring")
        };
        assert!(matches!(children["new_map"], ProjectedAuthoring::Opaque));
    }

    #[test]
    fn project_list_elements_without_alignment_uses_legacy_union_projection() {
        let current = Value::Concrete(ConcreteValue::List(vec![
            union_projection_item("first", true),
            union_projection_item("second", true),
        ]));
        let expected = Value::Concrete(ConcreteValue::List(vec![
            union_projection_item("first", false),
            union_projection_item("second", false),
        ]));
        let explicit = ExplicitFieldsViewNode::ListElements {
            elements: vec![
                ExplicitFieldsViewNode::from_desired(union_projection_element("authored_a")),
                ExplicitFieldsViewNode::from_desired(union_projection_element("authored_b")),
            ],
        };
        let stored_cases = [
            None,
            Some(Value::Concrete(ConcreteValue::String(
                "wrong stored shape".into(),
            ))),
            Some(Value::Concrete(ConcreteValue::List(vec![
                union_projection_item("first", true),
            ]))),
        ];

        for stored in &stored_cases {
            let stored_snapshot = stored.as_ref().map(Value::to_snapshot);
            let projected = project_value(
                current.to_snapshot(),
                stored_snapshot.as_ref(),
                ProjectionDesiredValue::Conservative,
                &explicit,
                None,
                empty_defs_for_schema_walks(),
                &crate::differ::exact_comparison_context_for_tests(),
            );
            crate::assert_differ_eq!(projected.value, (expected).to_snapshot());

            let ProjectedAuthoring::LegacyList { element } = projected.authoring else {
                panic!("unaligned ListElements must use legacy-list authoring");
            };
            assert_union_projection_authoring(element.as_ref());
        }
    }

    #[test]
    fn project_list_elements_projects_ambiguous_and_unmatched_items_through_union() {
        let duplicate = union_projection_item("duplicate", true);
        let unmatched = union_projection_item("unmatched", true);
        let stored = Value::Concrete(ConcreteValue::List(vec![
            duplicate.clone(),
            duplicate.clone(),
        ]));
        let current = Value::Concrete(ConcreteValue::List(vec![duplicate, unmatched]));
        let explicit = ExplicitFieldsViewNode::ListElements {
            elements: vec![
                ExplicitFieldsViewNode::from_desired(union_projection_element("authored_a")),
                ExplicitFieldsViewNode::from_desired(union_projection_element("authored_b")),
            ],
        };

        let projected = project_value(
            (current).to_snapshot(),
            Some(&(stored).to_snapshot()),
            ProjectionDesiredValue::Conservative,
            &explicit,
            None,
            empty_defs_for_schema_walks(),
            &crate::differ::exact_comparison_context_for_tests(),
        );
        crate::assert_differ_eq!(
            projected.value,
            (Value::Concrete(ConcreteValue::List(vec![
                union_projection_item("duplicate", false),
                union_projection_item("unmatched", false),
            ])))
            .to_snapshot()
        );

        let ProjectedAuthoring::AlignedList { elements } = projected.authoring else {
            panic!("paired ListElements must keep aligned authoring");
        };
        assert_eq!(elements.len(), 2);
        for element in &elements {
            assert_union_projection_authoring(element);
        }
    }

    fn keyed_value(key: &str, value: &str) -> Value {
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
    }

    fn authored_keyed_value() -> ExplicitFields {
        ExplicitFields::Struct {
            children: HashMap::from([
                ("key".to_string(), ExplicitFields::Leaf),
                ("value".to_string(), ExplicitFields::Leaf),
            ]),
        }
    }

    #[test]
    fn project_list_elements_drops_unrecorded_elements_without_changing_legacy_fallbacks() {
        let authored = keyed_value("deregistration_delay.timeout_seconds", "60");
        let default = keyed_value("stickiness.type", "lb_cookie");
        let stored = Value::Concrete(ConcreteValue::List(vec![authored.clone(), default.clone()]));
        let current = Value::Concrete(ConcreteValue::List(vec![default.clone(), authored.clone()]));
        let explicit = ExplicitFields::ListElements {
            elements: vec![authored_keyed_value(), ExplicitFields::Unrecorded],
        };
        let desired = Value::Concrete(ConcreteValue::List(vec![authored.clone()]));

        crate::assert_differ_eq!(
            project_against_stored(current.clone(), stored, desired, &explicit),
            Value::Concrete(ConcreteValue::List(vec![authored]))
        );

        let legacy = ExplicitFields::List {
            element: Box::new(authored_keyed_value()),
        };
        crate::assert_differ_eq!(project(current.clone(), &legacy), current);

        let pending =
            PendingRemovals::try_new([vec!["value".to_string(), "value".to_string()]]).unwrap();
        let root = ExplicitFields::Struct {
            children: HashMap::from([("value".to_string(), ExplicitFields::Leaf)]),
        };
        let view = ExplicitFieldsView::new(&root, Some(&pending));
        let attributes = CanonicalComparisonAttributes::from_unschematized(
            crate::resource::UnschematizedComparisonAttributes::new(HashMap::from([(
                "value".to_string(),
                current.clone(),
            )])),
        );
        let projected = ExplicitProjection::conservative(
            &attributes,
            &view,
            None,
            &crate::differ::exact_comparison_context_for_tests(),
        )
        .project_attributes(attributes.clone());
        crate::assert_differ_eq!(
            crate::test_support::available_value(projected.attributes().get("value").unwrap()),
            current
        );
    }

    #[test]
    fn project_list_elements_keeps_unrecorded_element_ambiguous_in_desired() {
        let item = |kind: &str, include_server: bool| {
            let mut fields = IndexMap::from([
                (
                    "id".to_string(),
                    Value::Concrete(ConcreteValue::String("same".into())),
                ),
                (
                    "kind".to_string(),
                    Value::Concrete(ConcreteValue::String(kind.to_string().into())),
                ),
            ]);
            if include_server {
                fields.insert(
                    "server".to_string(),
                    Value::Concrete(ConcreteValue::Bool(true)),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let first = item("first", true);
        let second = item("second", true);
        let current = Value::Concrete(ConcreteValue::List(vec![first, second]));
        let desired = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
            ConcreteValue::Map(IndexMap::from([(
                "id".to_string(),
                Value::Concrete(ConcreteValue::String("same".into())),
            )])),
        )]));
        let explicit = ExplicitFields::ListElements {
            elements: vec![
                ExplicitFields::Unrecorded,
                ExplicitFields::Struct {
                    children: HashMap::from([
                        ("id".to_string(), ExplicitFields::Leaf),
                        ("kind".to_string(), ExplicitFields::Leaf),
                    ]),
                },
            ],
        };

        crate::assert_differ_eq!(
            project_against_stored(current.clone(), current, desired, &explicit),
            Value::Concrete(ConcreteValue::List(vec![
                item("first", false),
                item("second", false),
            ]))
        );
    }

    #[test]
    fn saved_plan_projection_keeps_hash_evidence_and_propagates_verification_errors() {
        let live: Value = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(
                ConcreteValue::String("private".into()),
            )),
        ));
        let hash = crate::value::redact_secrets_in_value(&live).unwrap();
        let authored = SnapshotValue::Concrete(ConcreteValue::Map(IndexMap::from([
            (
                "key".into(),
                SnapshotValue::Concrete(ConcreteValue::String("authored".into())),
            ),
            ("value".into(), hash.clone()),
        ])));
        let default = SnapshotValue::Concrete(ConcreteValue::Map(IndexMap::from([
            (
                "key".into(),
                SnapshotValue::Concrete(ConcreteValue::String("default".into())),
            ),
            (
                "value".into(),
                SnapshotValue::Concrete(ConcreteValue::String("provider".into())),
            ),
        ])));
        let observed =
            SnapshotValue::Concrete(ConcreteValue::List(vec![default.clone(), authored.clone()]));
        let stored = SnapshotValue::Concrete(ConcreteValue::List(vec![authored.clone(), default]));
        let desired = SnapshotValue::Concrete(ConcreteValue::List(vec![authored.clone()]));
        let canonicalize = |value: SnapshotValue| {
            CanonicalComparisonAttributes::from_unschematized(
                crate::resource::UnschematizedComparisonAttributes::new(HashMap::from([(
                    "items".into(),
                    value,
                )])),
            )
        };
        let current = canonicalize(observed);
        let stored = canonicalize(stored);
        let desired = canonicalize(desired);
        let explicit = ExplicitFieldsViewNode::Struct {
            children: HashMap::from([(
                "items".into(),
                ExplicitFieldsViewNode::ListElements {
                    elements: vec![
                        ExplicitFieldsViewNode::from_desired(authored_keyed_value()),
                        ExplicitFieldsViewNode::Unrecorded,
                    ],
                },
            )]),
        };
        let masked = crate::resource::ResolvedIgnoreChanges::default().mask_comparison_attributes(
            &desired,
            &current,
            Some(&stored),
            None,
        );
        let projected = crate::differ::ObservationComparison::with_observation(|comparison| {
            ExplicitProjection::for_desired(
                &masked,
                &ExplicitFieldsView {
                    node: explicit.clone(),
                },
                None,
                comparison,
            )
            .current()
            .into_attributes()
        })
        .unwrap();
        crate::assert_differ_eq!(
            projected.get("items"),
            Some(&SnapshotValue::Concrete(ConcreteValue::List(vec![
                authored
            ])))
        );
        let unavailable = SnapshotValue::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(SnapshotValue::Concrete(
                ConcreteValue::Map(IndexMap::from([("opaque".into(), hash.clone())])),
            )),
        ));
        let result = crate::differ::ObservationComparison::with_observation(|comparison| {
            crate::differ::type_aware_equal(
                &unavailable,
                &hash,
                None,
                empty_defs_for_schema_walks(),
                comparison,
            )
        });
        assert!(
            matches!(&result, Err(crate::differ::ComparisonError::Secret(crate::value::SerializationError::UnavailableSecret(error))) if error.path() == "(secret)")
        );
        for rendered in [
            result.as_ref().unwrap_err().to_string(),
            format!("{result:?}"),
        ] {
            assert!(!rendered.contains("opaque"), "{rendered}");
        }
    }

    #[test]
    fn conservative_projection_keeps_uniquely_paired_unrecorded_element() {
        let item = keyed_value("uncertain", "one");
        let current = Value::Concrete(ConcreteValue::List(vec![item.clone()]));
        let explicit = ExplicitFields::ListElements {
            elements: vec![ExplicitFields::Unrecorded],
        };

        crate::assert_differ_eq!(
            project_conservatively_against_stored(current.clone(), current, &explicit),
            Value::Concrete(ConcreteValue::List(vec![item]))
        );
    }

    #[test]
    fn project_list_elements_keeps_unrecorded_current_when_desired_element_is_unknown() {
        let current_item = Value::Concrete(ConcreteValue::String("rtb-1".into()));
        let current = Value::Concrete(ConcreteValue::List(vec![current_item.clone()]));
        let desired = Value::Concrete(ConcreteValue::List(vec![Value::Deferred(
            DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
                crate::resource::PendingReRead::not_found(),
            )),
        )]));
        let explicit = ExplicitFields::ListElements {
            elements: vec![ExplicitFields::Unrecorded],
        };

        crate::assert_differ_eq!(
            project_against_stored(current.clone(), current, desired, &explicit),
            Value::Concrete(ConcreteValue::List(vec![current_item])),
            "an unresolved desired element cannot prove that the paired current element is server-added"
        );
    }

    #[test]
    fn project_list_elements_recurses_into_nested_list_inside_struct() {
        let authored = keyed_value("authored", "one");
        let default = keyed_value("default", "two");
        let value = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "settings".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "attributes".to_string(),
                Value::Concrete(ConcreteValue::List(vec![authored.clone(), default.clone()])),
            )]))),
        )])));
        let explicit = ExplicitFields::Struct {
            children: HashMap::from([(
                "settings".to_string(),
                ExplicitFields::Struct {
                    children: HashMap::from([(
                        "attributes".to_string(),
                        ExplicitFields::ListElements {
                            elements: vec![authored_keyed_value(), ExplicitFields::Unrecorded],
                        },
                    )]),
                },
            )]),
        };
        let desired = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "settings".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "attributes".to_string(),
                Value::Concrete(ConcreteValue::List(vec![authored.clone()])),
            )]))),
        )])));

        let projected = project_against_stored(value.clone(), value, desired, &explicit);
        let Value::Concrete(ConcreteValue::Map(root)) = projected else {
            panic!("expected root map");
        };
        let Value::Concrete(ConcreteValue::Map(settings)) = &root["settings"] else {
            panic!("expected settings map");
        };
        crate::assert_differ_eq!(
            settings["attributes"],
            Value::Concrete(ConcreteValue::List(vec![authored]))
        );
    }

    #[test]
    fn project_list_elements_keeps_ambiguous_elements_and_drops_unique_unrecorded_peer() {
        let duplicate = keyed_value("duplicate", "same");
        let unique = keyed_value("unique", "value");
        let stored = Value::Concrete(ConcreteValue::List(vec![
            duplicate.clone(),
            duplicate.clone(),
            unique.clone(),
        ]));
        let current = Value::Concrete(ConcreteValue::List(vec![duplicate.clone(), unique.clone()]));
        let explicit = ExplicitFields::ListElements {
            elements: vec![
                ExplicitFields::Unrecorded,
                ExplicitFields::Unrecorded,
                ExplicitFields::Unrecorded,
            ],
        };
        let desired = Value::Concrete(ConcreteValue::List(Vec::new()));

        crate::assert_differ_eq!(
            project_against_stored(current, stored, desired, &explicit),
            Value::Concrete(ConcreteValue::List(vec![duplicate]))
        );
    }

    #[test]
    fn project_list_elements_hides_paired_default_drift_but_keeps_unmatched_addition() {
        let authored = keyed_value("authored", "one");
        let stored_default = keyed_value("default", "original");
        let changed_default = keyed_value("default", "changed");
        let out_of_band = keyed_value("out-of-band", "new");
        let stored = Value::Concrete(ConcreteValue::List(vec![authored.clone(), stored_default]));
        let current = Value::Concrete(ConcreteValue::List(vec![
            authored.clone(),
            changed_default,
            out_of_band.clone(),
        ]));
        let explicit = ExplicitFields::ListElements {
            elements: vec![authored_keyed_value(), ExplicitFields::Unrecorded],
        };
        let desired = Value::Concrete(ConcreteValue::List(vec![authored.clone()]));

        crate::assert_differ_eq!(
            project_against_stored(current, stored, desired, &explicit),
            Value::Concrete(ConcreteValue::List(vec![authored, out_of_band]))
        );
    }

    #[test]
    fn project_mismatched_shape_keeps_value() {
        // Authoring says Struct, value is a String — keep value as-is.
        let value = Value::Concrete(ConcreteValue::String("oops".into()));
        let explicit = ExplicitFields::Struct {
            children: HashMap::new(),
        };
        let result = project(value.clone(), &explicit);
        crate::assert_differ_eq!(result, value);
    }

    #[test]
    fn project_attributes_drops_top_level_unauthored() {
        let attrs = HashMap::from([
            ("a".to_string(), Value::Concrete(ConcreteValue::Int(1))),
            (
                "server_only".to_string(),
                Value::Concrete(ConcreteValue::Int(99)),
            ),
        ]);
        let explicit = ExplicitFields::Struct {
            children: HashMap::from([("a".into(), ExplicitFields::Leaf)]),
        };
        let result = project_attributes(attrs, &explicit);
        assert_eq!(result.len(), 1);
        assert!(result.contains_key("a"));
    }

    #[test]
    fn project_attributes_passes_through_when_explicit_is_leaf() {
        let attrs = HashMap::from([("a".to_string(), Value::Concrete(ConcreteValue::Int(1)))]);
        let result = project_attributes(attrs.clone(), &ExplicitFields::Leaf);
        crate::assert_differ_eq!(result, attrs);
    }

    #[test]
    fn project_attributes_passes_through_when_unrecorded() {
        // carina#3280: a legacy state row with no authoring record (a
        // for-loop child persisted before the expansion path populated
        // attributes correctly). `Unrecorded` is the typed signal —
        // pass the attrs through so downstream equality can compare
        // them against `desired`. Distinct from `Struct { children: {} }`
        // which means "user authored an empty struct here".
        let attrs = HashMap::from([
            ("a".to_string(), Value::Concrete(ConcreteValue::Int(1))),
            (
                "b".to_string(),
                Value::Concrete(ConcreteValue::String("x".into())),
            ),
        ]);
        let result = project_attributes(attrs.clone(), &ExplicitFields::Unrecorded);
        crate::assert_differ_eq!(result, attrs);
    }

    #[test]
    fn project_attributes_drops_top_level_unauthored_when_struct_children_empty() {
        // Counterpart to `project_attributes_passes_through_when_unrecorded`:
        // `Struct { children: {} }` is *not* the "no record" signal —
        // it means "user authored an empty struct at this position" —
        // and projection correctly drops every attribute. The two
        // shapes are structurally distinct so callers no longer have
        // to disambiguate at runtime (carina#3280).
        let attrs = HashMap::from([("a".to_string(), Value::Concrete(ConcreteValue::Int(1)))]);
        let explicit = ExplicitFields::Struct {
            children: HashMap::new(),
        };
        let result = project_attributes(attrs, &explicit);
        assert!(result.is_empty(), "empty Struct must drop all attrs");
    }

    #[test]
    fn merge_recurses_into_nested_struct_children() {
        let a = ExplicitFields::Struct {
            children: HashMap::from([(
                "outer".into(),
                ExplicitFields::Struct {
                    children: HashMap::from([("a".into(), ExplicitFields::Leaf)]),
                },
            )]),
        };
        let b = ExplicitFields::Struct {
            children: HashMap::from([(
                "outer".into(),
                ExplicitFields::Struct {
                    children: HashMap::from([("b".into(), ExplicitFields::Leaf)]),
                },
            )]),
        };
        let ExplicitFields::Struct { children } = merge(a, b) else {
            panic!()
        };
        let ExplicitFields::Struct {
            children: inner, ..
        } = &children["outer"]
        else {
            panic!()
        };
        assert_eq!(inner.len(), 2);
    }
}
