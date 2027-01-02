//! Dependency phases and the managed-row persistence boundary.
use super::*;

impl PartialOrd for ResolvedResourceId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ResolvedResourceId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            &self.provider,
            &self.resource_type,
            self.identity_str(),
            &self.provider_instance,
        )
            .cmp(&(
                &other.provider,
                &other.resource_type,
                other.identity_str(),
                &other.provider_instance,
            ))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResolvedDependencies(BTreeSet<ResolvedResourceId>);

impl ResolvedDependencies {
    pub fn iter(&self) -> impl Iterator<Item = &ResolvedResourceId> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, dependency: &ResolvedResourceId) -> bool {
        self.0.contains(dependency)
    }

    pub fn insert(&mut self, dependency: ResolvedResourceId) -> bool {
        self.0.insert(dependency)
    }

    pub fn extend(&mut self, dependencies: impl IntoIterator<Item = ResolvedResourceId>) {
        self.0.extend(dependencies);
    }
}

/// Parser-phase dependency fields that must be consumed by graph resolution.
///
/// The dependency phase is a type parameter on [`Resource`] and
/// [`DataSource`]. Resolved wrappers hold the same payload with `D = ()`, so
/// parser spellings cannot survive into post-resolution code as silently empty
/// collections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnexpandedDependencyFields<B: BindingAddress = AbsoluteBindingAddress> {
    pub value_bindings: BTreeSet<B>,
    pub depends_on: crate::parser::UnexpandedDependencies<B>,
}

impl<B: BindingAddress> Default for UnexpandedDependencyFields<B> {
    fn default() -> Self {
        Self {
            value_bindings: BTreeSet::new(),
            depends_on: Default::default(),
        }
    }
}
impl UnexpandedDependencyFields<RelativeBindingName> {
    pub(crate) fn resolve_bindings(
        self,
        resolve: &mut impl FnMut(RelativeBindingName) -> AbsoluteBindingAddress,
    ) -> UnexpandedDependencyFields<AbsoluteBindingAddress> {
        UnexpandedDependencyFields {
            value_bindings: self.value_bindings.into_iter().map(&mut *resolve).collect(),
            depends_on: self.depends_on.resolve_bindings(resolve),
        }
    }
}
impl UnexpandedDependencyFields<AbsoluteBindingAddress> {
    pub(crate) fn map_absolute_bindings(
        &mut self,
        map: &mut impl FnMut(&AbsoluteBindingAddress) -> AbsoluteBindingAddress,
    ) {
        self.value_bindings = std::mem::take(&mut self.value_bindings)
            .into_iter()
            .map(|binding| map(&binding))
            .collect();
        self.depends_on.map_absolute_bindings(map);
    }
}

impl FromIterator<ResolvedResourceId> for ResolvedDependencies {
    fn from_iter<T: IntoIterator<Item = ResolvedResourceId>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl IntoIterator for ResolvedDependencies {
    type Item = ResolvedResourceId;
    type IntoIter = std::collections::btree_set::IntoIter<ResolvedResourceId>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

pub(crate) const SYNTHETIC_TYPE_PREFIX: &str = "__";

/// Managed-resource destroy-ordering addresses in the saved-plan format.
///
/// Unlike [`ResolvedDependencies`], this set can never contain plan-scoped
/// nodes such as data sources or waits. Live projections come from
/// [`StateDestroyDependencies::to_persisted`], whose live inputs are minted only
/// by the expanded-graph projection in [`crate::resolved_graph`]. Persisted data
/// must cross [`Self::decode_persisted`]; no public insertion, direct
/// deserialization, or `FromIterator` route exists.
/// The tuple constructor is private:
///
/// ```compile_fail,E0423
/// use carina_core::resource::PersistedDestroyDependencies;
/// let _ = PersistedDestroyDependencies(std::collections::BTreeSet::new());
/// ```
///
/// Raw decoding must validate managed-row shape:
///
/// ```compile_fail,E0277
/// use carina_core::resource::PersistedDestroyDependencies;
/// let _: PersistedDestroyDependencies = serde_json::from_str("[]").unwrap();
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PersistedDestroyDependencies(BTreeSet<ResolvedResourceId>);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("dependency `{0}` is not a managed state row")]
pub struct NotAManagedRow(pub ResolvedResourceId);

impl PersistedDestroyDependencies {
    /// Whether an address can belong to a managed state row. Configuration
    /// ownership (including data-source exclusion) needs the caller's graph.
    /// Indexed and keyed deferred members have the same shape as other rows.
    pub fn is_managed_row_address(dependency: &ResolvedResourceId) -> bool {
        !dependency.provider().is_empty()
            && !dependency
                .resource_type()
                .starts_with(SYNTHETIC_TYPE_PREFIX)
    }

    /// Decode the persisted set after proving every address has managed-row
    /// shape. Data-source exclusion remains a writer-side graph invariant;
    /// unlike scheduler nodes, a dangling data-source address is not
    /// distinguishable from a managed row that left the configuration.
    pub fn decode_persisted(
        dependencies: BTreeSet<ResolvedResourceId>,
    ) -> Result<Self, NotAManagedRow> {
        if let Some(dependency) = dependencies
            .iter()
            .find(|dependency| !Self::is_managed_row_address(dependency))
        {
            return Err(NotAManagedRow(dependency.clone()));
        }
        Ok(Self(dependencies))
    }

    pub fn iter(&self) -> impl Iterator<Item = &ResolvedResourceId> {
        self.0.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, dependency: &ResolvedResourceId) -> bool {
        self.0.contains(dependency)
    }

    /// Union two values that have already crossed the graph-projection seam.
    pub fn extend_projected(&mut self, dependencies: &Self) {
        self.0.extend(dependencies.0.iter().cloned());
    }

    /// Project persisted row edges back to scheduler edges for delete plans.
    pub fn to_resolved_dependencies(&self) -> ResolvedDependencies {
        self.0.iter().cloned().collect()
    }

    /// Rewrite only the address spelling of already-projected rows.
    ///
    /// This supports state-format canonicalization without opening a route to
    /// insert data-source or wait IDs into persisted dependencies.
    pub fn try_map_addresses<E: From<NotAManagedRow>>(
        self,
        mut map: impl FnMut(ResolvedResourceId) -> Result<ResolvedResourceId, E>,
    ) -> Result<Self, E> {
        self.0
            .into_iter()
            .map(&mut map)
            .collect::<Result<BTreeSet<_>, _>>()
            .and_then(|dependencies| Self::decode_persisted(dependencies).map_err(E::from))
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn from_test_dependencies(
        dependencies: impl IntoIterator<Item = ResolvedResourceId>,
    ) -> Self {
        Self(dependencies.into_iter().collect())
    }
}

pub(crate) fn deserialize_persisted_destroy_dependencies<'de, D>(
    deserializer: D,
) -> Result<PersistedDestroyDependencies, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let dependencies = BTreeSet::<ResolvedResourceId>::deserialize(deserializer)?;
    PersistedDestroyDependencies::decode_persisted(dependencies).map_err(serde::de::Error::custom)
}

/// Provenance of a managed-row dependency in state v23.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StateDependencyKind {
    Value,
    OrderOnlyThroughWait,
    NotRecorded,
}

impl StateDependencyKind {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Value, _) | (_, Self::Value) => Self::Value,
            (Self::NotRecorded, _) | (_, Self::NotRecorded) => Self::NotRecorded,
            (Self::OrderOnlyThroughWait, Self::OrderOnlyThroughWait) => Self::OrderOnlyThroughWait,
        }
    }
}

/// State-only destroy edges. Saved plans use [`SavedPlanDestroyDependencies`].
/// Only the live graph projection can construct edges with known provenance;
/// converting a saved projection cannot supply a kind.
///
/// ```compile_fail,E0624
/// use carina_core::resource::{StateDestroyDependencies, StateDependencyKind};
/// let _ = StateDestroyDependencies::from_graph_projection(
///     std::iter::empty(), StateDependencyKind::Value);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StateDestroyDependencies(BTreeMap<ResolvedResourceId, StateDependencyKind>);

#[derive(Serialize, Deserialize)]
struct StateDependencyEntry {
    #[serde(flatten)]
    id: ResolvedResourceId,
    // Earlier v23 writers did not record dependency kinds.
    #[serde(default = "missing_state_dependency_kind")]
    kind: StateDependencyKind,
}

fn missing_state_dependency_kind() -> StateDependencyKind {
    StateDependencyKind::NotRecorded
}

impl Serialize for StateDestroyDependencies {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.iter().map(|(id, kind)| StateDependencyEntry {
            id: id.clone(),
            kind: *kind,
        }))
    }
}

impl StateDestroyDependencies {
    pub(crate) fn from_graph_projection(
        dependencies: impl IntoIterator<Item = ResolvedResourceId>,
        kind: StateDependencyKind,
    ) -> Self {
        Self(dependencies.into_iter().map(|id| (id, kind)).collect())
    }

    /// Restore address-only dependencies without claiming recorded provenance.
    pub fn without_recorded_kinds(dependencies: PersistedDestroyDependencies) -> Self {
        Self(
            dependencies
                .0
                .into_iter()
                .map(|id| (id, StateDependencyKind::NotRecorded))
                .collect(),
        )
    }

    pub fn to_persisted(&self) -> PersistedDestroyDependencies {
        PersistedDestroyDependencies(self.0.keys().cloned().collect())
    }

    pub fn iter(&self) -> impl Iterator<Item = &ResolvedResourceId> {
        self.0.keys()
    }

    pub fn kind(&self, dependency: &ResolvedResourceId) -> Option<StateDependencyKind> {
        self.0.get(dependency).copied()
    }

    pub fn backfill_kinds(&mut self, desired: &Self) {
        for (id, kind) in &mut self.0 {
            if *kind == StateDependencyKind::NotRecorded
                && let Some(desired_kind) = desired.kind(id)
            {
                *kind = desired_kind;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn contains(&self, dependency: &ResolvedResourceId) -> bool {
        self.0.contains_key(dependency)
    }

    pub fn extend_projected(&mut self, dependencies: &Self) {
        for (id, kind) in &dependencies.0 {
            self.0
                .entry(id.clone())
                .and_modify(|existing| *existing = existing.merge(*kind))
                .or_insert(*kind);
        }
    }

    /// Retain selected addresses without changing their recorded kinds.
    pub fn retain(&mut self, mut keep: impl FnMut(&ResolvedResourceId) -> bool) {
        self.0.retain(|id, _| keep(id));
    }

    pub fn to_resolved_dependencies(&self) -> ResolvedDependencies {
        self.iter().cloned().collect()
    }

    pub fn try_map_addresses<E: From<NotAManagedRow>>(
        self,
        mut map: impl FnMut(ResolvedResourceId) -> Result<ResolvedResourceId, E>,
    ) -> Result<Self, E> {
        let mut mapped = Self::default();
        for (id, kind) in self.0 {
            let id = map(id)?;
            if !PersistedDestroyDependencies::is_managed_row_address(&id) {
                return Err(NotAManagedRow(id).into());
            }
            mapped.insert_projected(id, kind);
        }
        Ok(mapped)
    }

    /// Map an already admitted set for in-memory projections through moves,
    /// whose destinations are managed rows, merging kinds on collision.
    /// This is not a decode route.
    pub(crate) fn map_addresses(
        self,
        mut map: impl FnMut(ResolvedResourceId) -> ResolvedResourceId,
    ) -> Self {
        let mut mapped = Self::default();
        for (id, kind) in self.0 {
            mapped.insert_projected(map(id), kind);
        }
        mapped
    }

    fn insert_projected(&mut self, id: ResolvedResourceId, kind: StateDependencyKind) {
        self.0
            .entry(id)
            .and_modify(|existing| *existing = existing.merge(kind))
            .or_insert(kind);
    }

    #[cfg(any(test, feature = "test-utils"))]
    #[doc(hidden)]
    pub fn from_test_dependencies(
        dependencies: impl IntoIterator<Item = ResolvedResourceId>,
    ) -> Self {
        Self::without_recorded_kinds(PersistedDestroyDependencies::from_test_dependencies(
            dependencies,
        ))
    }
}

pub(crate) fn deserialize_state_destroy_dependencies<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<StateDestroyDependencies, D::Error> {
    let entries = Vec::<StateDependencyEntry>::deserialize(deserializer)?;
    let mut dependencies = StateDestroyDependencies::default();
    for StateDependencyEntry { id, kind } in entries {
        if !PersistedDestroyDependencies::is_managed_row_address(&id) {
            return Err(serde::de::Error::custom(NotAManagedRow(id)));
        }
        dependencies
            .0
            .entry(id)
            .and_modify(|existing| *existing = existing.merge(kind))
            .or_insert(kind);
    }
    Ok(dependencies)
}

/// Destroy dependencies carried by saved-plan fields.
///
/// Live plans retain their graph-recorded kinds in memory. Serialization always
/// writes the address-only saved-plan format; loading it restores NotRecorded
/// kinds because those bytes contain no provenance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedPlanDestroyDependencies(StateDestroyDependencies);

impl From<StateDestroyDependencies> for SavedPlanDestroyDependencies {
    fn from(dependencies: StateDestroyDependencies) -> Self {
        Self(dependencies)
    }
}

impl SavedPlanDestroyDependencies {
    pub fn into_state(self) -> StateDestroyDependencies {
        self.0
    }

    pub(crate) fn extend_projected(&mut self, dependencies: &StateDestroyDependencies) {
        self.0.extend_projected(dependencies);
    }
}

impl std::ops::Deref for SavedPlanDestroyDependencies {
    type Target = StateDestroyDependencies;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Serialize for SavedPlanDestroyDependencies {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.to_persisted().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SavedPlanDestroyDependencies {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_persisted_destroy_dependencies(deserializer)
            .map(StateDestroyDependencies::without_recorded_kinds)
            .map(Self)
    }
}

/// Producer attributes read by a value-reference dependency edge.
///
/// This is scheduler metadata, never a provider/state value. `Unknown` is
/// conservative and prevents update/update edge relaxation; `Known` records
/// the exact top-level attributes read from the dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ResolvedDependencyRead {
    Known(BTreeSet<String>),
    Unknown,
}

/// Whether an edge was authored directly or added through a wait's value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DependencyRoute {
    #[default]
    Direct,
    ThroughWait,
}

impl DependencyRoute {
    fn is_direct(&self) -> bool {
        *self == Self::Direct
    }

    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::ThroughWait, Self::ThroughWait) => Self::ThroughWait,
            _ => Self::Direct,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolvedDependencyReads(
    BTreeMap<ResolvedResourceId, ResolvedDependencyProvenance>,
);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedDependencyProvenance {
    read: ResolvedDependencyRead,
    // Consumer attributes and their first scoped reference to this resolved id.
    references: IndexMap<String, String>,
    route: DependencyRoute,
}

impl ResolvedDependencyProvenance {
    fn new(read: ResolvedDependencyRead, route: DependencyRoute) -> Self {
        Self {
            read,
            references: IndexMap::new(),
            route,
        }
    }
}

#[derive(Serialize)]
struct ResolvedDependencyReadWireRef<'a> {
    id: &'a ResolvedResourceId,
    read: &'a ResolvedDependencyRead,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    references: &'a IndexMap<String, String>,
    #[serde(skip_serializing_if = "DependencyRoute::is_direct")]
    route: DependencyRoute,
}

#[derive(Deserialize)]
struct ResolvedDependencyReadWire {
    id: ResolvedResourceId,
    read: ResolvedDependencyRead,
    #[serde(default)]
    references: IndexMap<String, String>,
    #[serde(default)]
    route: DependencyRoute,
}

impl Serialize for ResolvedDependencyReads {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeSeq;

        let mut sequence = serializer.serialize_seq(Some(self.0.len()))?;
        for (id, provenance) in &self.0 {
            sequence.serialize_element(&ResolvedDependencyReadWireRef {
                id,
                read: &provenance.read,
                references: &provenance.references,
                route: provenance.route,
            })?;
        }
        sequence.end()
    }
}

impl<'de> Deserialize<'de> for ResolvedDependencyReads {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;

        let entries = Vec::<ResolvedDependencyReadWire>::deserialize(deserializer)?;
        let mut reads = BTreeMap::new();
        for entry in entries {
            let provenance = ResolvedDependencyProvenance {
                read: entry.read,
                references: entry.references,
                route: entry.route,
            };
            if reads.insert(entry.id.clone(), provenance).is_some() {
                return Err(D::Error::custom(format!(
                    "duplicate resolved dependency-read address {}",
                    entry.id,
                )));
            }
        }
        Ok(Self(reads))
    }
}

impl ResolvedDependencyReads {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn unknown_for(dependencies: &ResolvedDependencies) -> Self {
        Self(
            dependencies
                .iter()
                .cloned()
                .map(|id| {
                    (
                        id,
                        ResolvedDependencyProvenance::new(
                            ResolvedDependencyRead::Unknown,
                            DependencyRoute::Direct,
                        ),
                    )
                })
                .collect(),
        )
    }

    #[cfg(test)]
    pub(crate) fn insert_known(&mut self, id: ResolvedResourceId, attribute: impl Into<String>) {
        self.insert_read(
            id,
            ResolvedDependencyRead::Known(BTreeSet::from([attribute.into()])),
            DependencyRoute::Direct,
        );
    }

    fn insert_read(
        &mut self,
        id: ResolvedResourceId,
        read: ResolvedDependencyRead,
        route: DependencyRoute,
    ) -> &mut ResolvedDependencyProvenance {
        self.0
            .entry(id)
            .and_modify(|provenance| {
                match (&mut provenance.read, &read) {
                    (
                        ResolvedDependencyRead::Known(attributes),
                        ResolvedDependencyRead::Known(new),
                    ) => {
                        attributes.extend(new.iter().cloned());
                    }
                    (_, ResolvedDependencyRead::Unknown) => {
                        provenance.read = ResolvedDependencyRead::Unknown;
                    }
                    (ResolvedDependencyRead::Unknown, ResolvedDependencyRead::Known(_)) => {}
                }
                provenance.route = provenance.route.merge(route);
            })
            .or_insert_with(|| ResolvedDependencyProvenance::new(read, route))
    }

    #[cfg(test)]
    pub(crate) fn insert_unknown(&mut self, id: ResolvedResourceId) {
        self.insert_read(id, ResolvedDependencyRead::Unknown, DependencyRoute::Direct);
    }

    pub(crate) fn ensure_unknown(&mut self, id: ResolvedResourceId, route: DependencyRoute) {
        self.0
            .entry(id)
            .and_modify(|provenance| provenance.route = provenance.route.merge(route))
            .or_insert_with(|| {
                ResolvedDependencyProvenance::new(ResolvedDependencyRead::Unknown, route)
            });
    }

    pub(crate) fn extend_unknown(&mut self, reads: Self) {
        for (id, provenance) in reads.0 {
            self.ensure_unknown(id, provenance.route);
        }
    }

    pub(crate) fn record_reference(
        &mut self,
        id: ResolvedResourceId,
        producer_attribute: Option<&str>,
        attribute: &str,
        hint: &str,
        route: DependencyRoute,
    ) {
        let read = producer_attribute.map_or(ResolvedDependencyRead::Unknown, |attribute| {
            ResolvedDependencyRead::Known(BTreeSet::from([attribute.to_owned()]))
        });
        self.insert_read(id, read, route)
            .references
            .entry(attribute.to_owned())
            .or_insert_with(|| hint.to_owned());
    }

    pub(crate) fn is_through_wait_only(&self, id: &ResolvedResourceId) -> bool {
        self.0
            .get(id)
            .is_some_and(|provenance| provenance.route == DependencyRoute::ThroughWait)
    }

    pub(crate) fn referencing_attributes(
        &self,
        id: &ResolvedResourceId,
    ) -> impl Iterator<Item = (&str, &str)> {
        self.0.get(id).into_iter().flat_map(|provenance| {
            provenance
                .references
                .iter()
                .map(|(attribute, hint)| (attribute.as_str(), hint.as_str()))
        })
    }

    pub(crate) fn known_attributes(&self, id: &ResolvedResourceId) -> Option<&BTreeSet<String>> {
        match self.0.get(id).map(|provenance| &provenance.read) {
            Some(ResolvedDependencyRead::Known(attributes)) => Some(attributes),
            Some(ResolvedDependencyRead::Unknown) | None => None,
        }
    }
}

mod deferred_phase {
    use super::*;
    pub trait Sealed<B: BindingAddress> {
        fn retain(
            &mut self,
            bindings: BTreeSet<B>,
            origin: Option<&crate::parser::DeclarationLocation>,
        );
    }
    impl<B: BindingAddress> Sealed<B> for UnexpandedDependencyFields<B> {
        fn retain(
            &mut self,
            bindings: BTreeSet<B>,
            origin: Option<&crate::parser::DeclarationLocation>,
        ) {
            // Runtime constructors can lack parser metadata. The AnalysisTree
            // boundary rejects those inputs; parsed children retain the
            // iterable origin along with every dependency it contributed.
            if let Some(origin) = origin {
                let mut origins = self.depends_on.binding_reference_origins().to_vec();
                origins.extend(
                    bindings
                        .iter()
                        .cloned()
                        .map(|binding| crate::parser::Located::new(origin.clone(), binding)),
                );
                self.depends_on.set_binding_reference_origins(origins);
            }
            self.value_bindings.extend(bindings);
        }
    }
    impl<B: BindingAddress> Sealed<B> for () {
        fn retain(
            &mut self,
            _bindings: BTreeSet<B>,
            _origin: Option<&crate::parser::DeclarationLocation>,
        ) {
        }
    }
}
pub trait DeferredDependencyPhase<B: BindingAddress>: Clone + deferred_phase::Sealed<B> {}
impl<B: BindingAddress> DeferredDependencyPhase<B> for UnexpandedDependencyFields<B> {}
impl<B: BindingAddress> DeferredDependencyPhase<B> for () {}
pub(crate) fn retain_deferred_iterable_dependencies<
    B: BindingAddress,
    D: DeferredDependencyPhase<B>,
>(
    dependencies: &mut D,
    bindings: BTreeSet<B>,
    origin: Option<&crate::parser::DeclarationLocation>,
) {
    deferred_phase::Sealed::retain(dependencies, bindings, origin);
}

/// Compiled graph metadata for children that will materialize during apply.
/// It contains addresses and their managed-row projections, never Values or
/// live handles. Only graph resolution can mint a nonempty template.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeferredDependencyTemplate {
    value: ResolvedDependencies,
    explicit: ResolvedDependencies,
    persisted_value: SavedPlanDestroyDependencies,
    persisted_explicit: SavedPlanDestroyDependencies,
    reads: ResolvedDependencyReads,
}
impl DeferredDependencyTemplate {
    pub(crate) fn from_graph(
        value: ResolvedDependencies,
        explicit: ResolvedDependencies,
        persisted_value: StateDestroyDependencies,
        persisted_explicit: StateDestroyDependencies,
        reads: ResolvedDependencyReads,
    ) -> Self {
        Self {
            value,
            explicit,
            persisted_value: persisted_value.into(),
            persisted_explicit: persisted_explicit.into(),
            reads,
        }
    }
    pub fn dependencies(&self) -> ResolvedDependencies {
        self.value
            .iter()
            .chain(self.explicit.iter())
            .cloned()
            .collect()
    }
    pub(crate) fn is_through_wait_only(&self, dependency: &ResolvedResourceId) -> bool {
        !self.explicit.contains(dependency) && self.reads.is_through_wait_only(dependency)
    }
    pub(crate) fn materialize<S>(
        &self,
        mut resource: Resource<S, NoPlaceholder, AbsoluteBindingAddress, ()>,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<ResolvedResource<S>, ResolvedResourceError> {
        resolve_resource_ignore_changes(&mut resource, schemas)?;
        Ok(self.with_resource(resource))
    }
    pub(crate) fn with_resource<S, P: ValueKind>(
        &self,
        resource: Resource<S, P, AbsoluteBindingAddress, ()>,
    ) -> ResolvedResource<S, P> {
        ResolvedResource::from_resolved_parts_with_reads(
            resource,
            self.value.clone(),
            self.explicit.clone(),
            self.reads.clone(),
        )
        .with_persisted_destroy_dependencies(
            self.persisted_value.clone().into_state(),
            self.persisted_explicit.clone().into_state(),
        )
    }
    #[cfg(any(test, feature = "test-utils"))]
    pub fn empty_for_test() -> Self {
        Self::from_graph(
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dependency_id(identity: &'static str) -> ResolvedResourceId {
        ResolvedResourceId::with_provider_identity("mock", "test.resource", identity, None)
    }

    #[test]
    fn saved_dependency_fields_write_only_addresses_and_load_not_recorded_kinds() {
        // Plain fields need no serde attributes to enforce the saved format.
        #[derive(Serialize, Deserialize)]
        struct SavedFields {
            dependencies: SavedPlanDestroyDependencies,
        }

        let id = dependency_id("cert");
        let fields = SavedFields {
            dependencies: StateDestroyDependencies::from_graph_projection(
                [id.clone()],
                StateDependencyKind::OrderOnlyThroughWait,
            )
            .into(),
        };
        assert_eq!(
            fields.dependencies.kind(&id),
            Some(StateDependencyKind::OrderOnlyThroughWait)
        );
        let json = serde_json::to_string(&fields).unwrap();
        assert_eq!(
            json,
            format!(
                r#"{{"dependencies":{}}}"#,
                serde_json::to_string(&fields.dependencies.to_persisted()).unwrap()
            )
        );
        let loaded: SavedFields = serde_json::from_str(&json).unwrap();
        assert_eq!(
            loaded.dependencies.kind(&id),
            Some(StateDependencyKind::NotRecorded)
        );
        assert_eq!(serde_json::to_string(&loaded).unwrap(), json);
    }

    #[test]
    fn dependency_route_direct_wins_in_either_reference_order() {
        for routes in [
            [DependencyRoute::ThroughWait, DependencyRoute::Direct],
            [DependencyRoute::Direct, DependencyRoute::ThroughWait],
        ] {
            let id = dependency_id("cert");
            let mut reads = ResolvedDependencyReads::default();
            for route in routes {
                reads.record_reference(
                    id.clone(),
                    Some("identifier"),
                    "comment",
                    "ready.identifier",
                    route,
                );
            }
            assert!(!reads.is_through_wait_only(&id), "{routes:?}");
            assert_eq!(
                reads.known_attributes(&id),
                Some(&BTreeSet::from(["identifier".into()]))
            );
        }
    }

    #[test]
    fn dependency_route_through_wait_references_stay_through_wait() {
        let id = dependency_id("cert");
        let mut reads = ResolvedDependencyReads::default();
        for attribute in ["comment", "parent"] {
            reads.record_reference(
                id.clone(),
                Some("identifier"),
                attribute,
                "ready.identifier",
                DependencyRoute::ThroughWait,
            );
        }
        assert!(reads.is_through_wait_only(&id));
        assert_eq!(reads.referencing_attributes(&id).count(), 2);
    }

    #[test]
    fn dependency_route_legacy_constructors_are_direct() {
        let id = dependency_id("cert");
        let dependencies = [id.clone()].into_iter().collect();
        assert!(!ResolvedDependencyReads::unknown_for(&dependencies).is_through_wait_only(&id));
        for insert in [
            |reads: &mut ResolvedDependencyReads, id| reads.insert_known(id, "comment"),
            |reads: &mut ResolvedDependencyReads, id| reads.insert_unknown(id),
            |reads: &mut ResolvedDependencyReads, id| {
                reads.ensure_unknown(id, DependencyRoute::Direct)
            },
        ] {
            let mut reads = ResolvedDependencyReads::default();
            insert(&mut reads, id.clone());
            assert!(!reads.is_through_wait_only(&id));
            reads.record_reference(
                id.clone(),
                None,
                "comment",
                "ready",
                DependencyRoute::ThroughWait,
            );
            assert!(!reads.is_through_wait_only(&id));

            let mut reads = ResolvedDependencyReads::default();
            reads.record_reference(
                id.clone(),
                None,
                "comment",
                "ready",
                DependencyRoute::ThroughWait,
            );
            insert(&mut reads, id.clone());
            assert!(!reads.is_through_wait_only(&id));
        }
    }

    #[test]
    fn dependency_routes_round_trip_and_old_entries_default_to_direct() {
        let target = dependency_id("cert");
        let direct = dependency_id("other");
        let mut reads = ResolvedDependencyReads::default();
        reads.record_reference(
            target.clone(),
            Some("identifier"),
            "comment",
            "ready.identifier",
            DependencyRoute::ThroughWait,
        );
        reads.insert_unknown(direct.clone());
        let wire = serde_json::to_value(&reads).unwrap();
        assert_eq!(wire[0]["route"], "ThroughWait");
        assert!(wire[1].get("route").is_none());
        let decoded: ResolvedDependencyReads = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(decoded, reads);
        assert!(decoded.is_through_wait_only(&target));
        assert!(!decoded.is_through_wait_only(&direct));

        let mut old_wire = wire;
        old_wire[0].as_object_mut().unwrap().remove("route");
        let decoded: ResolvedDependencyReads = serde_json::from_value(old_wire.clone()).unwrap();
        assert!(!decoded.is_through_wait_only(&target));
        assert_eq!(serde_json::to_value(decoded).unwrap(), old_wire);
    }

    #[test]
    fn persisted_destroy_dependency_predicate_accepts_deferred_members() {
        for identity in ["records[0]", "records.prod", "records['prod-east']"] {
            let id = ResolvedResourceId::with_provider_identity(
                "mock",
                "test.resource",
                identity,
                Some("west".to_string()),
            );
            assert!(PersistedDestroyDependencies::is_managed_row_address(&id));
            let decoded = PersistedDestroyDependencies::decode_persisted(
                std::iter::once(id.clone()).collect(),
            )
            .expect("materialized deferred members are managed state rows");
            assert!(decoded.contains(&id));
        }
    }
}
