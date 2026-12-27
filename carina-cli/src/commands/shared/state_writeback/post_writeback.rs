use super::{
    ApplyStateSave, ApplyStateSaveInputs, CheckpointResult, DeletedInstanceKey, HashSet,
    ResourceId, StateAssemblyContext, StateFile, build_state_after_apply_with_comparisons,
};
use crate::commands::shared::managed_refresh::{MissingStateRetirements, SkippedRetirement};
use crate::error::StateRowFailure;

/// Assembled state, row failures, and the execution's outcomes.
///
/// Only `build_state` constructs this witness, capturing outcome identities
/// from the same execution used by that writeback step. Private fields keep
/// that pairing immutable until `into_parts` releases the state for export
/// materialization and persistence.
pub(crate) struct PostWritebackState {
    state: StateFile,
    execution_identities: HashSet<ResourceId>,
    skipped_retirements: Vec<SkippedRetirement>,
    failures: Vec<StateRowFailure>,
}

impl PostWritebackState {
    pub(super) fn post_apply_states(
        &self,
        resources: &[super::Resource<
            super::ModuleSource,
            carina_core::resource::NoPlaceholder,
            super::AbsoluteBindingAddress,
            (),
        >],
        data_source_values: &super::ExecutableDataSourceValues,
    ) -> super::PostApplyStates {
        let observations = super::managed_observations::ManagedObservations::from_saved_state(
            &self.state,
            resources
                .iter()
                .map(|resource| &resource.id)
                .chain(self.execution_identities.iter()),
        );
        super::PostApplyStates::from_observations(
            resources,
            observations,
            data_source_values.to_values(),
            &self.state,
        )
    }

    pub(crate) fn skipped_retirements(&self) -> &[SkippedRetirement] {
        &self.skipped_retirements
    }

    pub(crate) fn into_parts(self) -> (StateFile, Vec<StateRowFailure>) {
        (self.state, self.failures)
    }
}

impl<S: Clone> ApplyStateSaveInputs<S> {
    pub(crate) fn build_state(
        &self,
        mut state: StateFile,
        result: &CheckpointResult<S>,
    ) -> PostWritebackState {
        let recording_base = state.clone();
        state.apply_name_override_cleanup(&self.name_override_cleanup);
        let assembled = build_state_after_apply_with_comparisons(
            ApplyStateSave {
                state_file: state,
                sorted_resources: &self.sorted_resources,
                cumulative: result,
                plan: &self.plan,
                schemas: &self.schemas,
            },
            StateAssemblyContext {
                planned_secret_hashes: self.planned_secret_hashes.as_ref(),
                comparisons: &self.comparisons,
                references: self.references.as_ref(),
                final_desired: self.final_desired.as_ref(),
                removals: &self.removals,
                resolved_removals: &self.resolved_removals,
                releases: &self.releases,
                row_encoding: &self.row_encoding,
                recording_base: &recording_base,
            },
        );
        let (mut state, failures) = assembled.into_parts();
        let mut failed_addresses = failures
            .iter()
            .map(|failure| failure.id().clone())
            .collect::<indexmap::IndexSet<_>>();
        for authority in self.plan.move_authorities() {
            if failed_addresses.contains(authority.from())
                || failed_addresses.contains(authority.to())
            {
                failed_addresses.insert(authority.from().clone());
                failed_addresses.insert(authority.to().clone());
            }
        }
        #[allow(clippy::iter_over_hash_type)]
        // commutative: evidence is indexed by routed identity into an ordered map
        let recovery_missing = MissingStateRetirements::from_recovery(
            result.recovery_reads.values().filter(|read| {
                !result.applied_states.contains_key(read.id())
                    && !result.failed_refreshes.contains(read.id())
                    && !failed_addresses.contains(read.id())
            }),
            self.recovery_state.as_ref(),
        );
        let skipped_retirements = recovery_missing.retire_in(&mut state);
        let before_cleanup = state.clone();
        state.apply_name_override_cleanup(&self.name_override_cleanup);
        for id in &failed_addresses {
            state.restore_resource_row(&before_cleanup, id);
        }
        let execution_identities = result
            .applied_states
            .keys()
            .chain(
                result
                    .successfully_deleted
                    .iter()
                    .map(DeletedInstanceKey::id),
            )
            .cloned()
            .collect();
        PostWritebackState {
            state,
            execution_identities,
            skipped_retirements,
            failures,
        }
    }
}
