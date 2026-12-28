use std::collections::HashMap;

use carina_core::provider::{InFlightCreate, UnknownCreateOutcome};
use carina_core::resource::{ResolvedResource, ResolvedResourceId};

use super::ResourceStateEncodingError;

/// Desired metadata indexed by its own complete resource IDs. Create records
/// select their metadata through this index; callers cannot supply a row/record
/// pair directly to the state writers.
pub struct CreateRowResources<'a, S> {
    by_id: HashMap<ResolvedResourceId, CreateResource<'a, S>>,
}

enum CreateResource<'a, S> {
    Unique(&'a ResolvedResource<S>),
    Duplicate,
}

/// More than one desired resource supplied the same complete create address.
#[derive(Debug, thiserror::Error)]
#[error("duplicate create resource '{id}'")]
pub struct DuplicateCreateResource {
    pub id: Box<ResolvedResourceId>,
}

impl<'a, S> CreateRowResources<'a, S> {
    pub fn new(resources: impl IntoIterator<Item = &'a ResolvedResource<S>>) -> Self {
        let mut by_id = HashMap::new();
        for resource in resources {
            let id = resource.resolved_id();
            match by_id.entry(id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(CreateResource::Unique(resource));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.insert(CreateResource::Duplicate);
                }
            }
        }
        Self { by_id }
    }

    pub fn get(
        &self,
        id: &ResolvedResourceId,
    ) -> Result<&'a ResolvedResource<S>, ResourceStateEncodingError> {
        match self.by_id.get(id) {
            Some(CreateResource::Unique(resource)) => Ok(*resource),
            Some(CreateResource::Duplicate) => Err(DuplicateCreateResource {
                id: Box::new(id.clone()),
            }
            .into()),
            None => Err(ResourceStateEncodingError::MissingCreateResource {
                id: Box::new(id.clone().into_inner()),
            }),
        }
    }

    pub fn in_flight<'b>(
        &'b self,
        record: &'b InFlightCreate,
    ) -> Result<InFlightResource<'b, S>, ResourceStateEncodingError> {
        let id = ResolvedResourceId::new(record.id().clone());
        let resource = self.get(&id)?;
        Ok(InFlightResource {
            resource,
            record,
            id,
        })
    }

    pub fn outcome_unknown<'b>(
        &'b self,
        record: &'b UnknownCreateOutcome,
    ) -> Result<UnknownCreateResource<'b, S>, ResourceStateEncodingError> {
        let id = ResolvedResourceId::new(record.id().clone());
        let resource = self.get(&id)?;
        Ok(UnknownCreateResource {
            resource,
            record,
            id,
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
