use std::collections::HashSet;

use carina_core::parser::ResolvedDeferredForExpressions;
use carina_core::resource::{PendingResourceIdentityError, ResolvedResourceId, Resource};

use crate::error::AppError;

/// Desired addresses captured only after late identity resolution, including
/// children that retained deferred loops can still produce.
pub struct ResolvedDesiredAddresses<'a> {
    ids: HashSet<ResolvedResourceId>,
    deferred_for: &'a ResolvedDeferredForExpressions,
}

impl<'a> ResolvedDesiredAddresses<'a> {
    pub(super) fn from_resources(
        resources: &[Resource],
        deferred_for: &'a ResolvedDeferredForExpressions,
    ) -> Result<Self, AppError> {
        let ids = resources
            .iter()
            .map(|resource| {
                ResolvedResourceId::try_new(resource.id.clone())
                    .ok_or_else(|| PendingResourceIdentityError::new(resource.id.clone()))
            })
            .collect::<Result<HashSet<_>, _>>()?;
        Ok(Self { ids, deferred_for })
    }

    pub(super) fn can_produce(&self, id: &ResolvedResourceId) -> bool {
        self.ids.contains(id) || self.deferred_can_produce(id)
    }

    #[allow(clippy::iter_over_hash_type)] // Membership does not depend on iteration order.
    pub(super) fn contains_concrete_row(&self, id: &ResolvedResourceId) -> bool {
        self.ids.iter().any(|desired| {
            desired.provider() == id.provider()
                && desired.resource_type() == id.resource_type()
                && desired.identity() == id.identity()
        })
    }

    pub(super) fn deferred_can_produce(&self, id: &ResolvedResourceId) -> bool {
        self.deferred_for
            .iter()
            .any(|template| template.contains_managed_member(id))
    }

    pub(super) fn into_concrete_ids(self) -> HashSet<ResolvedResourceId> {
        self.ids
    }
}
