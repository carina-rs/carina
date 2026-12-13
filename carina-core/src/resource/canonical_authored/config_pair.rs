//! Configuration-owned canonical and authored views.

use super::*;
use crate::deps::sort_resources_by_dependencies;
use crate::differ::DeferredCreateTargets;
use crate::parser::{DeferredForPhaseTraversal, File, ResolvedDeferredForPhase};
use crate::resource::{LoopSlot, PlaceholderKind, Value};
use std::collections::BTreeMap;

/// Owns the evaluated configuration and its schema-resolved authored snapshots.
/// Resource mutations stay within this owner, so reference-source snapshots
/// cannot be minted from a caller-supplied resource vector.
#[derive(Debug, Clone)]
pub struct CanonicalConfigResourcePair<
    E,
    P: PlaceholderKind = NoPlaceholder,
    T: PlaceholderKind = LoopSlot,
    D = ResolvedDeferredForPhase<P, T, AbsoluteBindingAddress>,
> {
    parsed: File<E, P, T, D, AbsoluteBindingAddress>,
    unresolved: AuthoredResourceSnapshots<ModuleSource, UnexpandedDependencyFields, P>,
    /// Generated prefix values captured before persisted state can replace
    /// them with a pending re-read unknown. A post-refresh reconciliation
    /// restores these fallbacks first, then overlays only the refreshed
    /// current value or refreshed marker.
    prefix_fallbacks: Vec<BTreeMap<String, Value<P>>>,
}

/// Failure while canonicalizing resource values and assigning anonymous
/// identities inside a [`CanonicalConfigResourcePair`].
#[derive(Debug, thiserror::Error)]
pub enum CanonicalResourceIdentityError {
    #[error(transparent)]
    EnumCanonicalization(#[from] crate::value::EnumCanonicalizationError),
    #[error(transparent)]
    ProviderConfig(#[from] crate::value::ProviderConfigCanonicalizationError),
    #[error(transparent)]
    Identity(#[from] crate::identifier::AnonymousIdentityError),
}

type CanonicalConfigResourceParts<E, P, T, D> = (
    File<E, P, T, D, AbsoluteBindingAddress>,
    AuthoredResourceSnapshots<ModuleSource, UnexpandedDependencyFields, P>,
);

impl<
    E,
    P: PlaceholderKind,
    T: PlaceholderKind,
    D: DeferredForPhaseTraversal<P, T, AbsoluteBindingAddress>,
> CanonicalConfigResourcePair<E, P, T, D>
{
    pub(crate) fn new(
        parsed: File<E, P, T, D, AbsoluteBindingAddress>,
        unresolved: AuthoredResourceSnapshots<ModuleSource, UnexpandedDependencyFields, P>,
    ) -> Self {
        Self {
            parsed,
            unresolved,
            prefix_fallbacks: Vec::new(),
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(
        parsed: File<E, P, T, D, AbsoluteBindingAddress>,
        unresolved: Vec<Resource<ModuleSource, P>>,
    ) -> Self {
        Self::new(parsed, AuthoredResourceSnapshots::for_test(unresolved))
    }

    pub fn into_parts(self) -> CanonicalConfigResourceParts<E, P, T, D> {
        (self.parsed, self.unresolved)
    }

    /// The canonical evaluated configuration. Callers borrow every non-resource
    /// input from this file so it cannot drift from the resources consumed by
    /// reference resolution.
    pub fn parsed(&self) -> &File<E, P, T, D, AbsoluteBindingAddress> {
        &self.parsed
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn unresolved(&self) -> Vec<&Resource<ModuleSource, P>> {
        self.unresolved
            .snapshots()
            .iter()
            .map(AuthoredResourceSnapshot::as_resource)
            .collect()
    }

    /// Resolve `<attribute>_prefix` meta-attributes without releasing the
    /// canonical configuration back into an untyped `File`.
    pub fn resolve_attr_prefixes(
        self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<Self, String> {
        self.resolve_attr_prefixes_report(registry)
            .map_err(|errors| {
                errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
    }

    pub fn resolve_attr_prefixes_report(
        mut self,
        registry: &crate::schema::SchemaRegistry,
    ) -> Result<Self, Vec<crate::identifier::AttributePrefixFinding>> {
        let errors = crate::identifier::resolve_attr_prefix_findings(&mut self.parsed, registry)
            .into_live_findings();
        if errors.is_empty() {
            Ok(self)
        } else {
            Err(errors)
        }
    }

    /// Canonicalize values and assign anonymous identities without exposing
    /// the mutable resource slice held by the pair.
    pub fn canonicalize_and_compute_anonymous_identifiers(
        &mut self,
        registry: &crate::schema::SchemaRegistry,
        providers: &[crate::parser::ProviderConfig<P, AbsoluteBindingAddress>],
        factories: &[Box<dyn crate::provider::ProviderFactory>],
        conflict_policy: crate::identifier::AnonymousIdentityConflictPolicy,
    ) -> Result<(), CanonicalResourceIdentityError> {
        let resources = crate::value::canonicalize_resources_with_schemas(
            &mut self.parsed.resources,
            registry,
        )?;
        crate::identifier::compute_anonymous_identifiers_with_factories(
            resources,
            providers,
            factories,
            registry,
            conflict_policy,
        )
        .map_err(|error| match error {
            crate::identifier::AnonymousIdentityComputationError::ProviderConfig(error) => {
                CanonicalResourceIdentityError::ProviderConfig(error)
            }
            crate::identifier::AnonymousIdentityComputationError::Identity(error) => {
                CanonicalResourceIdentityError::Identity(error)
            }
        })
    }
}

impl<E> CanonicalConfigResourcePair<E> {
    pub fn from_resolved_file(
        parsed: crate::validation::ResolvedFile<E>,
        unresolved: AuthoredResourceSnapshots,
    ) -> Self {
        Self::new(parsed.into_file(), unresolved)
    }

    /// Dependency-sort the canonical evaluated resources without releasing
    /// the owned file or accepting a replacement resource vector.
    pub fn sorted_resources(&self) -> Result<Vec<Resource>, String> {
        sort_resources_by_dependencies(&self.parsed.resources)
    }

    /// Reconcile pending prefix values against state while retaining the
    /// resolver-owned evaluated file.
    pub fn reconcile_prefixed_names(
        &mut self,
        find_state: &dyn Fn(&str, &str, &str) -> Option<crate::identifier::PrefixStateInfo>,
    ) {
        let resource_count = self.parsed.resources.len(); // allow: direct — plan-time reconciliation
        if self.prefix_fallbacks.len() != resource_count {
            self.prefix_fallbacks = self
                .parsed
                .resources
                .iter()
                .map(|resource| {
                    resource
                        .prefixes
                        .keys()
                        .filter_map(|attribute| {
                            resource
                                .attributes
                                .get(attribute)
                                .cloned()
                                .map(|value| (attribute.clone(), value))
                        })
                        .collect()
                })
                .collect();
        }
        crate::identifier::reconcile_prefixed_names(&mut self.parsed.resources, find_state);
    }

    /// Rebuild prefix-owned desired values from the post-hydration current
    /// snapshot. Restoring the pending fallback before overlaying current
    /// or persisted state guarantees that clearing a marker cannot retain an
    /// unknown that came from the earlier identity pass, while an omitted
    /// readback still reuses the stored generated name.
    pub fn reconcile_refreshed_prefixed_names(
        &mut self,
        find_state: &dyn Fn(&str, &str, &str) -> Option<crate::identifier::PrefixStateInfo>,
    ) {
        let resources = &mut self.parsed.resources; // allow: direct — plan-time reconciliation
        for (resource, fallbacks) in resources.iter_mut().zip(&self.prefix_fallbacks) {
            for (attribute, value) in fallbacks {
                resource.set_attr(attribute.clone(), value.clone());
            }
        }
        crate::identifier::reconcile_prefixed_names(&mut self.parsed.resources, find_state);
    }

    /// Reconcile anonymous module-instance addresses against state without
    /// exposing a mutable resource vector.
    pub fn reconcile_anonymous_module_instances(
        &mut self,
        find_state_names_by_type: &dyn Fn(&str, &str) -> Vec<String>,
        claims: &crate::identifier::StateBlockClaims,
    ) where
        E: crate::parser::ExportParamLike<NoPlaceholder, AbsoluteBindingAddress>,
    {
        crate::module_resolver::reconcile_anonymous_module_instances(
            &mut self.parsed,
            find_state_names_by_type,
            claims,
        );
    }

    /// Partition and materialize this pair's own deferred-for templates as one
    /// atomic update of the owned evaluated file. Generated children and
    /// retained templates both inherit canonical attribute names from the
    /// already-resolved file.
    pub fn expand_deferred_for_expressions(
        &mut self,
        bindings: &crate::binding_index::IterableBindings<'_>,
        type_checks: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<
        (
            crate::parser::ResolvedDeferredForExpressions,
            DeferredCreateTargets,
        ),
        crate::parser::DeferredForExpansionError,
    > {
        let (selected, retained) = DeferredCreateTargets::partition_for_expansion(
            self.parsed.take_deferred_for_expressions(),
            bindings,
            type_checks.catalog(),
        );
        self.parsed.warnings.retain(|warning| {
            warning.kind != crate::parser::WarningKind::DeferredFor
                || !retained
                    .templates()
                    .iter()
                    .any(|deferred| deferred.location().matches_deferred_warning(warning))
        });
        self.parsed.replace_deferred_for_expressions(selected);
        self.parsed
            .expand_deferred_for_expressions(bindings, type_checks)?;
        let residual = self.parsed.deferred_for_expressions().clone();
        self.parsed
            .deferred_for_expressions_mut()
            .append_finalized(retained.templates().clone());
        Ok((residual, retained))
    }

    /// Run the provider-bound desired normalization pipeline on the owned
    /// evaluated resources and data sources.
    pub async fn prepare_desired_side_for_plan(
        &mut self,
        provider_configs: &[crate::parser::ProviderConfig<NoPlaceholder, AbsoluteBindingAddress>],
        normalizer: &dyn crate::provider::HostNormalizer,
        schemas: &crate::schema::SchemaRegistry,
    ) -> crate::provider::HostResult<()> {
        crate::value::canonicalize_data_sources_with_schemas(
            &mut self.parsed.data_sources,
            schemas,
        )?;
        crate::executor::normalized::apply_host_desired_normalization_slice(
            &mut self.parsed.resources,
            provider_configs,
            normalizer,
            schemas,
        )
        .await
    }

    /// Snapshot both owned inputs before reference substitution. The evaluated
    /// fallback retains its current canonical stage; binding matches can still
    /// select the separate, uncarried authored expressions.
    pub fn reference_sources(
        &self,
    ) -> Result<(AuthoredResourceSnapshots, AuthoredResourceSnapshots), String> {
        let evaluated = AuthoredResourceSnapshots {
            snapshots: self
                .sorted_resources()?
                .into_iter()
                .map(AuthoredResourceSnapshot)
                .collect(),
        };
        Ok((evaluated, self.unresolved.clone()))
    }
}
