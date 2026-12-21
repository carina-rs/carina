//! One live managed-resource read boundary for refresh and execution.

use std::time::Duration;

use crate::provider::{AppliedIdentifier, AppliedState, HostError, HostProvider, ReadOutcome};
use crate::resource::{ResourceId, SnapshotState};

/// Provider-side managed read request, also used by native transport forwarders
/// and providers' internal read-back operations.
///
/// Mirrors `read-request` in `wit/types.wit`; it has no operational fields today.
/// Explicit `Unbound` provider bounds retain the same request shape:
///
/// ```
/// use carina_core::{provider::{AppliedIdentifier, BoxFuture, Provider, ProviderResult, ReadOutcome, ReadRequest}, provider_text::Unbound, resource::ResourceId};
/// fn read_back<'a, P: Provider<Unbound>>(
///     provider: &'a P, id: &ResourceId, identifier: &AppliedIdentifier,
/// ) -> BoxFuture<'a, ProviderResult<ReadOutcome>> {
///     let _default_request = ReadRequest::default();
///     provider.read(id, identifier, ReadRequest)
/// }
/// ```
#[derive(Debug, Clone, Default)]
pub struct ReadRequest;

/// Permission to forward a host managed read dispatched by this module.
/// Only the Bound side requires this token; the provider boundary consumes it
/// and sends the provider a public [`ReadRequest`].
/// Data-source reads have a separate operation and do not use this request.
///
/// ```compile_fail,E0423
/// use carina_core::provider::HostReadRequest;
/// let request = HostReadRequest;
/// ```
///
/// ```compile_fail,E0451
/// use carina_core::provider::HostReadRequest;
/// let request = HostReadRequest { _private: () };
/// ```
///
/// ```compile_fail,E0599
/// use carina_core::provider::HostReadRequest;
/// let request = HostReadRequest::default();
/// ```
///
/// The public provider request cannot bypass the host classification boundary.
///
/// ```compile_fail,E0308
/// use carina_core::{provider::{AppliedIdentifier, HostProvider, ReadRequest}, resource::ResourceId};
/// fn bypass(provider: &dyn HostProvider, id: &ResourceId, identifier: &AppliedIdentifier) {
///     let _ = provider.read(id, identifier, ReadRequest);
/// }
/// ```
///
/// ```compile_fail,E0308
/// use carina_core::{provider::{AppliedIdentifier, Provider, ReadRequest}, provider_text::Bound, resource::ResourceId};
/// fn bypass<P: Provider<Bound>>(provider: &P, id: &ResourceId, identifier: &AppliedIdentifier) {
///     let _ = provider.read(id, identifier, ReadRequest::default());
/// }
/// ```
#[derive(Debug)]
pub struct HostReadRequest {
    _private: (),
}

/// A classified live read. Private fields prevent callers from fabricating
/// absence or recovering an unclassified provider result.
///
/// ```compile_fail,E0277
/// use carina_core::{managed_read::ManagedObservation, resource::{ResourceId, SnapshotState}};
/// let absent = SnapshotState::not_found(ResourceId::with_identity("test.Resource", "r"));
/// let read: ManagedObservation = absent.into();
/// ```
///
/// ```compile_fail,E0277
/// use carina_core::{managed_read::ManagedObservation, resource::{Current, ResourceId}};
/// let absent = Current::absent(ResourceId::with_identity("test.Resource", "r"));
/// let read: ManagedObservation = absent.into();
/// ```
#[derive(Debug, Clone)]
pub struct ManagedObservation {
    id: ResourceId,
    identifier: AppliedIdentifier,
    observed: Observed,
}

#[derive(Debug, Clone)]
enum Observed {
    Found(AppliedState),
    Absent(Option<HostError>),
}

/// Classify both provider answer forms once, before retry or caller handling.
/// No NotFound error can escape this boundary as a read failure.
fn classify_read(result: Result<ReadOutcome, HostError>) -> Result<Observed, HostError> {
    match result {
        Ok(ReadOutcome::Found { state }) => Ok(Observed::Found(state)),
        Ok(ReadOutcome::NotFound { .. }) => Ok(Observed::Absent(None)),
        Err(error @ HostError::NotFound(_)) => Ok(Observed::Absent(Some(error))),
        Err(error) => Err(error),
    }
}

impl ManagedObservation {
    pub fn id(&self) -> &ResourceId {
        &self.id
    }

    pub fn identifier(&self) -> &AppliedIdentifier {
        &self.identifier
    }

    pub fn is_absent(&self) -> bool {
        matches!(self.observed, Observed::Absent(_))
    }

    pub fn into_state(self) -> SnapshotState {
        match self.observed {
            Observed::Found(state) => state.into_state_for_writeback(),
            Observed::Absent(_) => SnapshotState::not_found(self.id),
        }
    }

    /// Polling needs an error for absence. Preserve a provider's diagnostic,
    /// using the caller's existing message for an absent result.
    pub fn into_present(
        self,
        missing_error: impl FnOnce() -> HostError,
    ) -> Result<SnapshotState, HostError> {
        self.into_present_or_else(|source| source.unwrap_or_else(missing_error))
    }

    /// Preserve the diagnostic source, if the provider used the error form.
    pub fn into_present_or_else<E>(
        self,
        missing_error: impl FnOnce(Option<HostError>) -> E,
    ) -> Result<SnapshotState, E> {
        match self.observed {
            Observed::Found(state) => Ok(state.into_state_for_writeback()),
            Observed::Absent(source) => Err(missing_error(source)),
        }
    }
}

/// One classified attempt. Polling loops own their retry and deadline policy.
pub async fn read_managed_resource_once<P: HostProvider + ?Sized>(
    provider: &P,
    id: &ResourceId,
    identifier: &AppliedIdentifier,
) -> Result<ManagedObservation, HostError> {
    let observed = classify_read(
        provider
            .read(id, identifier, HostReadRequest { _private: () })
            .await,
    )?;
    Ok(ManagedObservation {
        id: id.clone(),
        identifier: identifier.clone(),
        observed,
    })
}

/// Exercise native provider fixtures through the same classification as host reads.
#[cfg(any(test, feature = "test-utils"))]
pub async fn read_provider_once_for_test<P: crate::provider::Provider>(
    provider: P,
    id: &ResourceId,
    identifier: &AppliedIdentifier,
) -> Result<ManagedObservation, HostError> {
    read_managed_resource_once(
        &crate::provider::ProviderBoundary::fixture(provider),
        id,
        identifier,
    )
    .await
}

/// Read any managed instance, including a deposed generation. Both NotFound
/// answer forms mean absence; all other errors fail the read. Typed transient
/// errors receive three retries with 1s, 2s, 4s backoff. Pollers use the
/// single-attempt reader instead.
pub async fn read_managed_resource<P: HostProvider + ?Sized>(
    provider: &P,
    id: &ResourceId,
    identifier: &AppliedIdentifier,
) -> Result<ManagedObservation, HostError> {
    const MAX_RETRIES: u32 = 3;
    for attempt in 0..=MAX_RETRIES {
        match read_managed_resource_once(provider, id, identifier).await {
            Ok(observation) => return Ok(observation),
            Err(error) if attempt < MAX_RETRIES && error.is_transient() => {
                let delay = Duration::from_secs(1 << attempt);
                eprintln!(
                    "  Transient error reading {}, retrying in {}s...",
                    id,
                    delay.as_secs()
                );
                tokio::time::sleep(delay).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_both_not_found_answer_forms_classify_as_absent() {
        let id = ResourceId::with_provider_identity("mock", "test.resource", "r", None);
        for result in [
            Ok(ReadOutcome::not_found(id.clone())),
            Err(HostError::not_found("missing")),
        ] {
            assert!(matches!(classify_read(result), Ok(Observed::Absent(_))));
        }
        let state = AppliedState::new(id, "r-id", []).unwrap();
        assert!(matches!(
            classify_read(Ok(ReadOutcome::found(state))),
            Ok(Observed::Found(_))
        ));
        for error in [
            HostError::api_error("denied"),
            HostError::timeout("unavailable"),
            HostError::internal("broken"),
            HostError::invalid_input("invalid"),
        ] {
            let message = error.to_string();
            assert_eq!(
                classify_read(Err(error)).err().unwrap().to_string(),
                message
            );
        }
    }
}
