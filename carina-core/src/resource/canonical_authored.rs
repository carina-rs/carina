use super::{
    AbsoluteBindingAddress, ModuleSource, NoPlaceholder, Resource, UnexpandedDependencyFields,
};

type AbsoluteResource<S, D> = Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>;

/// Owns snapshots captured before canonical values replace authored expressions.
#[derive(Debug, Clone)]
pub struct AuthoredResourceSnapshots<S = ModuleSource, D = UnexpandedDependencyFields> {
    snapshots: Vec<AuthoredResourceSnapshot<S, D>>,
}

impl<S, D> AuthoredResourceSnapshots<S, D> {
    pub fn capture(resources: Vec<Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>>) -> Self {
        Self {
            snapshots: resources
                .into_iter()
                .map(AuthoredResourceSnapshot)
                .collect(),
        }
    }

    pub fn snapshots(&self) -> &[AuthoredResourceSnapshot<S, D>] {
        &self.snapshots
    }
}

/// An authored side obtained from its snapshot owner, distinct from a resource
/// selected as the canonical side.
#[derive(Debug, Clone)]
pub struct AuthoredResourceSnapshot<S = ModuleSource, D = UnexpandedDependencyFields>(
    Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>,
);

impl<S, D> AuthoredResourceSnapshot<S, D> {
    pub fn as_resource(&self) -> &Resource<S, NoPlaceholder, AbsoluteBindingAddress, D> {
        &self.0
    }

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

    /// Retain the paired authored snapshot while advancing the canonical stage.
    pub fn with_canonical<N>(
        self,
        canonical: Resource<S, NoPlaceholder, AbsoluteBindingAddress, N>,
    ) -> CanonicalAuthoredPair<S, N, D> {
        self.authored.pair_with(canonical)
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

impl<S: Clone, D: Clone> CanonicalAuthoredPair<S, D, D> {
    /// Bootstrap reads the canonical configuration itself and has no separate
    /// authored view at this boundary.
    pub fn bootstrap_self_pair(
        resource: Resource<S, NoPlaceholder, AbsoluteBindingAddress, D>,
    ) -> Self {
        let mut snapshots = AuthoredResourceSnapshots::capture(vec![resource.clone()]);
        snapshots.snapshots.pop().unwrap().pair_with(resource)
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
        let mut snapshots = AuthoredResourceSnapshots::capture(vec![authored]);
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
        let snapshots = AuthoredResourceSnapshots::capture(vec![authored.clone()]);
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
        let pair = pair.with_canonical(final_canonical.clone());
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
    fn canonical_authored_pair_bootstrap_self_pair_retains_both_views() {
        let mut resource = Resource::with_provider("mock", "test.Resource", "bootstrap", None)
            .with_attribute("name", string("bootstrap-generated"));
        resource.prefixes.insert("name".into(), "bootstrap-".into());
        let pair = CanonicalAuthoredPair::bootstrap_self_pair(resource.clone());
        assert_eq!(pair.canonical(), &resource);
        assert_eq!(pair.authored(), &resource);
    }
}
