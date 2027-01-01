//! Shared replacement/update patch helpers.

use crate::provider_call_time::ProviderCallTime;

use crate::resource::{DataSource, SnapshotState};

use super::basic::StartedBasicEffectResult;
use super::wait::{StartedEffect, WaitOutcome};
use crate::binding_index::SecretPreservingAttributes;

/// Result of executing a single effect.
pub(super) enum SingleEffectResult<'a, S> {
    RecordCreate(crate::replacement::CreatePermit),
    Preparation {
        write: usize,
        outcome: Result<super::basic::PreparedBasicRequest, super::EffectFailureKind>,
    },
    Materialized {
        outcome: Result<super::input_discharge::PreparedCohort<S>, super::EffectFailureKind>,
    },
    Takeover {
        started: StartedEffect<'a, S>,
        action: Box<super::deferred_dispatch::DeferredChildAction<S>>,
        outcome: Result<Option<SnapshotState>, super::EffectFailureKind>,
        duration: ProviderCallTime,
    },
    Import {
        started: StartedEffect<'a, S>,
        outcome: super::import::ImportOutcome,
        duration: ProviderCallTime,
    },
    /// Create/Update/Delete completed (wraps BasicEffectResult)
    Basic(Box<StartedBasicEffectResult<'a, S>>),
    ReadNoOp,
    /// Apply-time data-source read outcome. Successful reads publish
    /// their returned state under the data-source binding before
    /// downstream effects are scheduled.
    Read {
        started: StartedEffect<'a, S>,
        slot: crate::data_source_value::DeferredReadSlot,
        resource: Box<
            DataSource<
                S,
                crate::resource::NoPlaceholder,
                crate::resource::AbsoluteBindingAddress,
                (),
            >,
        >,
        outcome: Result<(SecretPreservingAttributes, SnapshotState), super::EffectFailureKind>,
        duration: ProviderCallTime,
    },
    /// `Effect::Wait` execution outcome. On success carries the
    /// captured target state so the parallel scheduler can register it
    /// under the wait binding for downstream resolution. On failure
    /// carries the wait binding so dependents can be marked failed.
    Wait {
        started: StartedEffect<'a, S>,
        binding: String,
        target_binding: crate::resource::AbsoluteBindingAddress,
        outcome: WaitOutcome,
        duration: ProviderCallTime,
    },
}
