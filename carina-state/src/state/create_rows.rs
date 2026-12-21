use std::collections::HashMap;

use carina_core::provider::{InFlightCreate, UnknownCreateOutcome};
use carina_core::resource::{ResolvedResource, ResolvedResourceId};

use super::ResourceStateEncodingError;

/// Desired metadata indexed by its own complete resource IDs. Create records
/// select their metadata through this index; callers cannot supply a row/record
/// pair directly to the state writers.
pub struct CreateRowResources<'a, S> {
    by_id: HashMap<ResolvedResourceId, &'a ResolvedResource<S>>,
}

impl<'a, S> CreateRowResources<'a, S> {
    pub fn new(resources: impl IntoIterator<Item = &'a ResolvedResource<S>>) -> Self {
        Self {
            by_id: resources
                .into_iter()
                .map(|resource| (resource.resolved_id(), resource))
                .collect(),
        }
    }

    pub fn in_flight<'b>(
        &'b self,
        record: &'b InFlightCreate,
    ) -> Result<InFlightResource<'b, S>, ResourceStateEncodingError> {
        let (id, resource) = self.by_id.get_key_value(record.id()).ok_or_else(|| {
            ResourceStateEncodingError::MissingCreateResource {
                id: Box::new(record.id().clone()),
            }
        })?;
        Ok(InFlightResource {
            resource,
            record,
            id: id.clone(),
        })
    }

    pub fn outcome_unknown<'b>(
        &'b self,
        record: &'b UnknownCreateOutcome,
    ) -> Result<UnknownCreateResource<'b, S>, ResourceStateEncodingError> {
        let (id, resource) = self.by_id.get_key_value(record.id()).ok_or_else(|| {
            ResourceStateEncodingError::MissingCreateResource {
                id: Box::new(record.id().clone()),
            }
        })?;
        Ok(UnknownCreateResource {
            resource,
            record,
            id: id.clone(),
        })
    }
}

/// An in-flight record and desired metadata selected by that record's full ID.
///
/// ```compile_fail,E0451
/// use carina_core::{provider::InFlightCreate, resource::ResolvedResource};
/// use carina_state::InFlightResource;
/// fn bypass(resource: &ResolvedResource, record: &InFlightCreate) {
///     let _ = InFlightResource { id: resource.resolved_id(), resource, record };
/// }
/// ```
pub struct InFlightResource<'a, S> {
    pub(super) id: ResolvedResourceId,
    pub(super) resource: &'a ResolvedResource<S>,
    pub(super) record: &'a InFlightCreate,
}

/// An unknown-outcome record and metadata selected by that record's full ID.
///
/// ```compile_fail,E0451
/// use carina_core::{provider::UnknownCreateOutcome, resource::ResolvedResource};
/// use carina_state::UnknownCreateResource;
/// fn bypass(resource: &ResolvedResource, record: &UnknownCreateOutcome) {
///     let _ = UnknownCreateResource { id: resource.resolved_id(), resource, record };
/// }
/// ```
pub struct UnknownCreateResource<'a, S> {
    pub(super) id: ResolvedResourceId,
    pub(super) resource: &'a ResolvedResource<S>,
    pub(super) record: &'a UnknownCreateOutcome,
}
