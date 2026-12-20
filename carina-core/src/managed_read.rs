//! One live managed-resource read boundary for refresh and execution.

use std::time::Duration;

use crate::provider::{
    AppliedIdentifier, AppliedState, HostError, HostProvider, ReadOutcome, ReadRequest,
};
use crate::resource::{ResourceId, SnapshotState};

/// A classified live read. Private fields prevent callers from fabricating
/// absence or recovering an unclassified provider result.
pub struct ManagedObservation {
    id: ResourceId,
    observed: Observed,
}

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
        match self.observed {
            Observed::Found(state) => Ok(state.into_state_for_writeback()),
            Observed::Absent(error) => Err(error.unwrap_or_else(missing_error)),
        }
    }
}

/// Read any managed instance, including a deposed generation. Both NotFound
/// answer forms mean absence; all other errors fail the read. Typed transient
/// errors receive three retries with the same 1s, 2s, 4s backoff everywhere.
pub async fn read_managed_resource<P: HostProvider + ?Sized>(
    provider: &P,
    id: &ResourceId,
    identifier: &AppliedIdentifier,
) -> Result<ManagedObservation, HostError> {
    const MAX_RETRIES: u32 = 3;
    for attempt in 0..=MAX_RETRIES {
        match classify_read(provider.read(id, identifier, ReadRequest).await) {
            Ok(observed) => {
                return Ok(ManagedObservation {
                    id: id.clone(),
                    observed,
                });
            }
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
