use super::{
    AbsoluteBindingAddress, ModuleSource, NoPlaceholder, ParserPlaceholder, ResolvedResource,
    Resource, SavedModuleSource, SnapshotLeaf, UnexpandedDependencyFields, ValueKind,
};

mod config_pair;
pub use config_pair::{CanonicalConfigResourcePair, CanonicalResourceIdentityError};

type AbsoluteResource<S, D, P = NoPlaceholder> = Resource<S, P, AbsoluteBindingAddress, D>;

/// Owns snapshots captured before canonical values replace authored expressions.
///
/// Only a configuration owner can capture the authored role. Two plain resources
/// cannot establish it, even by first wrapping the canonical resource.
///
/// ```compile_fail,E0599
/// use carina_core::resource::{AuthoredResourceSnapshots, Resource};
/// fn two_step_swap(canonical: Resource, authored: Resource) {
///     let _ = AuthoredResourceSnapshots::capture(vec![canonical])
///         .snapshots()[0].clone().pair_with(authored);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AuthoredResourceSnapshots<
    S = ModuleSource,
    D = UnexpandedDependencyFields,
    P: ValueKind = NoPlaceholder,
> {
    snapshots: Vec<AuthoredResourceSnapshot<S, D, P>>,
}

impl<S, D, P: ValueKind> AuthoredResourceSnapshots<S, D, P> {
    pub fn snapshots(&self) -> &[AuthoredResourceSnapshot<S, D, P>] {
        &self.snapshots
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(resources: Vec<AbsoluteResource<S, D, P>>) -> Self {
        Self {
            snapshots: resources
                .into_iter()
                .map(AuthoredResourceSnapshot)
                .collect(),
        }
    }
}

impl AuthoredResourceSnapshots<ModuleSource, UnexpandedDependencyFields, ParserPlaceholder> {
    pub(crate) fn from_config(snapshot: crate::config_loader::UnresolvedConfigSnapshot) -> Self {
        let parsed = crate::module_resolver::expand_root_directory_file(snapshot.into_inner());
        Self {
            snapshots: parsed
                .resources
                .into_iter()
                .map(AuthoredResourceSnapshot)
                .collect(),
        }
    }
}

impl<S, D> AuthoredResourceSnapshots<S, D, ParserPlaceholder> {
    pub fn into_expanded(
        self,
        schemas: &crate::schema::SchemaRegistry,
    ) -> Result<AuthoredResourceSnapshots<S, D>, super::ExpansionError> {
        Ok(AuthoredResourceSnapshots {
            snapshots: self
                .snapshots
                .into_iter()
                .map(|snapshot| {
                    snapshot
                        .0
                        .into_expanded(schemas)
                        .map(AuthoredResourceSnapshot)
                })
                .collect::<Result<_, _>>()?,
        })
    }
}

/// An authored side obtained from its snapshot owner, distinct from a resource
/// selected as the canonical side. Saved plans preserve this role during decoding.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
#[serde(bound(
    serialize = "AbsoluteResource<S, D, P>: serde::Serialize",
    deserialize = "AbsoluteResource<S, D, P>: serde::Deserialize<'de>"
))]
pub struct AuthoredResourceSnapshot<
    S = ModuleSource,
    D = UnexpandedDependencyFields,
    P: ValueKind = NoPlaceholder,
>(AbsoluteResource<S, D, P>);

impl<S, D, P: ValueKind> AuthoredResourceSnapshot<S, D, P> {
    pub fn as_resource(&self) -> &AbsoluteResource<S, D, P> {
        &self.0
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(resource: AbsoluteResource<S, D, P>) -> Self {
        Self(resource)
    }
}

impl<S, D, P: ValueKind> std::ops::Deref for AuthoredResourceSnapshot<S, D, P> {
    type Target = AbsoluteResource<S, D, P>;
    fn deref(&self) -> &Self::Target {
        self.as_resource()
    }
}

impl<D, P: ValueKind> From<AuthoredResourceSnapshot<ModuleSource, D, P>>
    for AuthoredResourceSnapshot<SavedModuleSource, D, P>
{
    fn from(snapshot: AuthoredResourceSnapshot<ModuleSource, D, P>) -> Self {
        Self(snapshot.0.into())
    }
}

impl<S: Clone, D: Clone> AuthoredResourceSnapshot<S, D, SnapshotLeaf> {
    pub fn to_value_resource(
        &self,
    ) -> Result<AuthoredResourceSnapshot<S, D>, super::UnavailableSecretError> {
        self.0.to_value_resource().map(AuthoredResourceSnapshot)
    }

    pub fn rehydrate_secrets<T, E>(
        &self,
        evaluated: &AbsoluteResource<T, E>,
    ) -> Result<AuthoredResourceSnapshot<S, D>, crate::value::SecretRehydrationSiteError> {
        crate::value::rehydrate_resource_secrets(&self.0, evaluated).map(AuthoredResourceSnapshot)
    }
}

impl<S: Clone> crate::effect::deps::UnresolvedResource<S> {
    pub fn redacted_snapshot<T>(
        &self,
        evaluated: &ResolvedResource<T>,
    ) -> Result<AuthoredResourceSnapshot<S, (), SnapshotLeaf>, crate::value::SerializationError>
    {
        crate::value::redact_secrets_in_resource_using_evaluated(
            self.as_resource(),
            evaluated.as_inner(),
        )
        .map(AuthoredResourceSnapshot)
    }
}

impl crate::resolved_graph::ResolvedInitialCreatePlan {
    /// Bootstrap input sources are paired only by the owner of the bootstrap configuration.
    pub fn bootstrap_pairs(&self) -> Vec<CanonicalAuthoredPair> {
        self.input_resources()
            .iter()
            .cloned()
            .map(|resource| AuthoredResourceSnapshot(resource.clone()).pair_with(resource))
            .collect()
    }
}

impl<S, D> AuthoredResourceSnapshot<S, D> {
    /// Mint a pair at the boundary that owns both resource views.
    ///
    /// The two roles cannot be exchanged at this boundary.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::resource::{AuthoredResourceSnapshot, Resource};
    /// fn swapped(canonical: Resource, authored: AuthoredResourceSnapshot) {
    ///     let _ = AuthoredResourceSnapshot::pair_with(canonical, authored);
    /// }
    /// ```
    pub fn pair_with<C>(
        mut self,
        canonical: Resource<S, NoPlaceholder, AbsoluteBindingAddress, C>,
    ) -> CanonicalAuthoredPair<S, C, D> {
        assert_eq!(
            canonical.id.provider, self.0.id.provider,
            "paired resolved resource resources must keep provider order stable"
        );
        assert_eq!(
            canonical.id.resource_type, self.0.id.resource_type,
            "paired resolved resource resources must keep type order stable"
        );
        assert_eq!(
            canonical.id.provider_instance, self.0.id.provider_instance,
            "paired resolved resource resources must keep provider instance order stable"
        );
        self.0.id.clone_from(&canonical.id);
        CanonicalAuthoredPair {
            canonical,
            authored: self,
        }
    }
}

/// A canonical resource and its uncarried authored dependency snapshot.
///
/// Both fields are private. Snapshot owners mint pairs through the distinct
/// authored side; consumers cannot interchange two plain resources.
/// Bootstrap pairing requires the typed bootstrap configuration owner.
///
/// ```compile_fail,E0599
/// use carina_core::resource::{CanonicalAuthoredPair, Resource};
/// fn non_bootstrap_self_pair(canonical: Resource) {
///     let _ = CanonicalAuthoredPair::bootstrap_self_pair(canonical);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct CanonicalAuthoredPair<
    S = ModuleSource,
    C = UnexpandedDependencyFields,
    D = UnexpandedDependencyFields,
> {
    canonical: Resource<S, NoPlaceholder, AbsoluteBindingAddress, C>,
    authored: AuthoredResourceSnapshot<S, D>,
}

impl<S, C, D> CanonicalAuthoredPair<S, C, D> {
    pub fn canonical(&self) -> &Resource<S, NoPlaceholder, AbsoluteBindingAddress, C> {
        &self.canonical
    }

    pub fn authored(&self) -> &Resource<S, NoPlaceholder, AbsoluteBindingAddress, D> {
        self.authored.as_resource()
    }

    pub fn into_authored(self) -> Resource<S, NoPlaceholder, AbsoluteBindingAddress, D> {
        self.authored.0
    }

    /// Retain the paired authored snapshot while advancing to a resolved canonical stage.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::resource::{CanonicalAuthoredPair, Resource};
    /// fn plain_canonical(pair: CanonicalAuthoredPair, resource: Resource) {
    ///     let _ = pair.with_canonical(resource.into_value_snapshot());
    /// }
    /// ```
    pub fn with_canonical(self, canonical: ResolvedResource<S>) -> CanonicalAuthoredPair<S, (), D> {
        self.authored.pair_with(canonical.into_inner())
    }

    pub(crate) fn into_parts(self) -> (AbsoluteResource<S, C>, AbsoluteResource<S, D>) {
        (self.canonical, self.authored.0)
    }

    pub(crate) fn into_carried_authored(
        self,
    ) -> Resource<S, NoPlaceholder, AbsoluteBindingAddress, D> {
        let mut authored = self.authored.0;
        crate::identifier::carry_prefix_canonicalization(&self.canonical, &mut authored);
        authored
    }
}

impl<S: Clone> CanonicalAuthoredPair<S> {
    pub(crate) fn into_cascade_values(mut self) -> Self {
        let mut carried = self.authored.0.clone();
        crate::identifier::carry_prefix_canonicalization(&self.canonical, &mut carried);
        self.canonical = carried;
        self
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl<S, C, D> CanonicalAuthoredPair<S, C, D> {
    pub fn for_test(
        canonical: &Resource<S, NoPlaceholder, AbsoluteBindingAddress, C>,
        authored: Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>,
    ) -> Self
    where
        S: Clone,
        C: Clone,
    {
        let mut snapshots = AuthoredResourceSnapshots::for_test(vec![authored]);
        snapshots
            .snapshots
            .pop()
            .unwrap()
            .pair_with(canonical.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::deps::UnresolvedResource;
    use crate::resource::{ConcreteValue, Value};

    fn string(value: &str) -> Value {
        Value::Concrete(ConcreteValue::String(value.into()))
    }

    #[test]
    fn canonical_authored_pair_advances_canonical_stage_without_carrying_snapshot() {
        let prefix = Value::root_resource_ref("src", "comment", vec![]);
        let comment = Value::root_resource_ref("other", "identifier", vec![]);
        let authored = Resource::with_provider("mock", "test.Resource", "authored", None)
            .with_attribute("name_prefix", prefix.clone())
            .with_attribute("comment", comment.clone());
        let mut canonical = Resource::with_provider("mock", "test.Resource", "canonical", None)
            .with_attribute("name", string("p1-generated"));
        canonical.prefixes.insert("name".into(), "p1-".into());
        let snapshots = AuthoredResourceSnapshots::for_test(vec![authored.clone()]);
        let pair = snapshots.snapshots()[0]
            .clone()
            .pair_with(canonical.clone());
        assert_eq!(pair.canonical(), &canonical);
        assert_eq!(pair.authored().id, canonical.id);
        assert_eq!(pair.authored().attributes, authored.attributes);
        assert_eq!(pair.authored().prefixes, authored.prefixes);

        let mut final_canonical = canonical.into_value_snapshot();
        final_canonical.set_attr("name", string("p2-reconciled"));
        final_canonical.prefixes.insert("name".into(), "p2-".into());
        let pair = pair.with_canonical(ResolvedResource::new(final_canonical.clone()));
        assert_eq!(pair.canonical(), &final_canonical);
        assert_eq!(pair.authored().attributes["name_prefix"], prefix);
        assert_eq!(pair.authored().attributes["comment"], comment);
        assert!(pair.authored().prefixes.is_empty());
        assert_eq!(snapshots.snapshots()[0].as_resource(), &authored);

        let unresolved = UnresolvedResource::paired(pair);
        assert_eq!(unresolved.as_resource().prefixes, final_canonical.prefixes);
        assert_eq!(
            unresolved.as_resource().attributes["name"],
            final_canonical.attributes["name"]
        );
        assert!(
            !unresolved
                .as_resource()
                .attributes
                .contains_key("name_prefix")
        );
        assert_eq!(unresolved.as_resource().attributes["comment"], comment);
    }

    #[test]
    fn canonical_config_pair_reference_sources_keep_each_stage() {
        let prefix = Value::root_resource_ref("src", "comment", vec![]);
        let authored = Resource::with_provider("mock", "test.Resource", "consumer", None)
            .with_attribute("name_prefix", prefix);
        let mut canonical = Resource::with_provider("mock", "test.Resource", "consumer", None)
            .with_attribute("name", string("p1-generated"));
        canonical.prefixes.insert("name".into(), "p1-".into());
        let pair = CanonicalConfigResourcePair::for_test(
            crate::parser::ExpandedInferredFile {
                resources: vec![canonical.clone()],
                ..Default::default()
            },
            vec![authored.clone()],
        );
        let (evaluated_sources, authored_sources) = pair.reference_sources().unwrap();
        assert_eq!(evaluated_sources.snapshots()[0].as_resource(), &canonical);
        assert_eq!(authored_sources.snapshots()[0].as_resource(), &authored);
    }

    #[test]
    fn authored_resource_snapshot_saved_encoding_is_transparent() {
        let resource =
            Resource::with_provider("mock", "test.Resource", "consumer", Some("west".into()))
                .with_root_binding("consumer")
                .with_attribute(
                    "name_prefix",
                    Value::root_resource_ref("src", "comment", vec![]),
                )
                .with_attribute("comment", string("unchanged"));
        let resource: AbsoluteResource<SavedModuleSource, (), SnapshotLeaf> =
            resource.into_value_snapshot().to_snapshot().into();
        let snapshot = AuthoredResourceSnapshot::for_test(resource.clone());
        let bytes = serde_json::to_vec_pretty(&resource).unwrap();
        assert_eq!(serde_json::to_vec_pretty(&snapshot).unwrap(), bytes);
        let decoded: AuthoredResourceSnapshot<SavedModuleSource, (), SnapshotLeaf> =
            serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded.as_resource(), &resource);
        assert_eq!(serde_json::to_vec_pretty(&decoded).unwrap(), bytes);
        let live = decoded.to_value_resource().unwrap();
        assert_eq!(
            live.attributes["name_prefix"],
            Value::root_resource_ref("src", "comment", vec![])
        );
    }

    #[test]
    fn canonical_authored_pair_bootstrap_self_pair_retains_both_views() {
        let mut resource = Resource::with_provider("mock", "test.Resource", "bootstrap", None)
            .with_attribute("name", string("bootstrap-generated"));
        resource.prefixes.insert("name".into(), "bootstrap-".into());
        let schemas = crate::schema::SchemaRegistry::new();
        let configuration = crate::parser::ExpandedInferredFile {
            resources: vec![
                Resource::with_provider("mock", "test.Resource", "other", None),
                resource.clone(),
            ],
            ..Default::default()
        };
        let bootstrap = crate::resolved_graph::ResolvedInitialCreatePlan::from_configuration(
            configuration,
            &resource.id,
            &schemas,
        )
        .unwrap();
        let mut pairs = bootstrap.bootstrap_pairs();
        assert_eq!(pairs.len(), 2);
        assert_eq!(
            pairs[0].canonical().id.identity_display().to_string(),
            "other"
        );
        assert_eq!(pairs[0].canonical(), pairs[0].authored());
        let pair = pairs.pop().unwrap();
        assert_eq!(pair.canonical(), &resource);
        assert_eq!(pair.authored(), &resource);
    }
}
