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

/// Managed-resource rows that may be persisted as destroy-ordering edges.
///
/// Unlike [`ResolvedDependencies`], this set can never contain plan-scoped
/// nodes such as data sources or waits. Non-empty values are minted only by
/// the expanded-graph projection in [`crate::resolved_graph`]. Persisted data
/// must cross [`Self::decode_persisted`]; no public insertion, direct
/// deserialization, or `FromIterator` route exists.
/// Nonempty projections are private to graph resolution:
///
/// ```compile_fail,E0624
/// use carina_core::resource::PersistedDestroyDependencies;
/// let _ = PersistedDestroyDependencies::from_graph_projection(std::iter::empty());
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
    pub(crate) fn from_graph_projection(
        dependencies: impl IntoIterator<Item = ResolvedResourceId>,
    ) -> Self {
        Self(dependencies.into_iter().collect())
    }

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
        Self::from_graph_projection(dependencies)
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolvedDependencyReads(
    BTreeMap<ResolvedResourceId, ResolvedDependencyProvenance>,
);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedDependencyProvenance {
    read: ResolvedDependencyRead,
    // Consumer attributes and their first scoped reference to this resolved id.
    references: IndexMap<String, String>,
}

impl ResolvedDependencyProvenance {
    fn new(read: ResolvedDependencyRead) -> Self {
        Self {
            read,
            references: IndexMap::new(),
        }
    }
}

#[derive(Serialize)]
struct ResolvedDependencyReadWireRef<'a> {
    id: &'a ResolvedResourceId,
    read: &'a ResolvedDependencyRead,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    references: &'a IndexMap<String, String>,
}

#[derive(Deserialize)]
struct ResolvedDependencyReadWire {
    id: ResolvedResourceId,
    read: ResolvedDependencyRead,
    #[serde(default)]
    references: IndexMap<String, String>,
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

    pub(crate) fn unknown_for(dependencies: &ResolvedDependencies) -> Self {
        Self(
            dependencies
                .iter()
                .cloned()
                .map(|id| {
                    (
                        id,
                        ResolvedDependencyProvenance::new(ResolvedDependencyRead::Unknown),
                    )
                })
                .collect(),
        )
    }

    pub(crate) fn insert_known(&mut self, id: ResolvedResourceId, attribute: impl Into<String>) {
        let attribute = attribute.into();
        self.0
            .entry(id)
            .and_modify(|provenance| {
                if let ResolvedDependencyRead::Known(attributes) = &mut provenance.read {
                    attributes.insert(attribute.clone());
                }
            })
            .or_insert_with(|| {
                ResolvedDependencyProvenance::new(ResolvedDependencyRead::Known(BTreeSet::from([
                    attribute,
                ])))
            });
    }

    pub(crate) fn insert_unknown(&mut self, id: ResolvedResourceId) {
        self.0
            .entry(id)
            .or_insert_with(|| ResolvedDependencyProvenance::new(ResolvedDependencyRead::Unknown))
            .read = ResolvedDependencyRead::Unknown;
    }

    pub(crate) fn ensure_unknown(&mut self, id: ResolvedResourceId) {
        self.0
            .entry(id)
            .or_insert_with(|| ResolvedDependencyProvenance::new(ResolvedDependencyRead::Unknown));
    }

    pub(crate) fn record_reference(&mut self, id: ResolvedResourceId, attribute: &str, hint: &str) {
        self.0
            .entry(id)
            .or_insert_with(|| ResolvedDependencyProvenance::new(ResolvedDependencyRead::Unknown))
            .references
            .entry(attribute.to_owned())
            .or_insert_with(|| hint.to_owned());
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
    #[serde(deserialize_with = "deserialize_persisted_destroy_dependencies")]
    persisted_value: PersistedDestroyDependencies,
    #[serde(deserialize_with = "deserialize_persisted_destroy_dependencies")]
    persisted_explicit: PersistedDestroyDependencies,
    reads: ResolvedDependencyReads,
}
impl DeferredDependencyTemplate {
    pub(crate) fn from_graph(
        value: ResolvedDependencies,
        explicit: ResolvedDependencies,
        persisted_value: PersistedDestroyDependencies,
        persisted_explicit: PersistedDestroyDependencies,
        reads: ResolvedDependencyReads,
    ) -> Self {
        Self {
            value,
            explicit,
            persisted_value,
            persisted_explicit,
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
            self.persisted_value.clone(),
            self.persisted_explicit.clone(),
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
