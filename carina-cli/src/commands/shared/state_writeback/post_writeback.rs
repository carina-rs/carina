use super::{
    AppError, ApplyStateSave, ApplyStateSaveInputs, DeletedInstanceKey, ExecutionResult, HashSet,
    ResourceId, StateFile, build_state_after_apply_with_comparisons,
};
use crate::commands::shared::managed_refresh::{MissingStateRetirements, SkippedRetirement};

/// State that completed writeback together with its execution's outcomes.
///
/// Only `build_state` constructs this witness, capturing outcome identities
/// from the same execution used by that writeback step. Private fields keep
/// that pairing immutable until `into_state` releases the state for export
/// materialization and persistence.
pub(crate) struct PostWritebackState {
    state: StateFile,
    execution_identities: HashSet<ResourceId>,
    skipped_retirements: Vec<SkippedRetirement>,
}

impl PostWritebackState {
    pub(crate) fn state(&self) -> &StateFile {
        &self.state
    }

    pub(super) fn execution_identities(&self) -> impl Iterator<Item = &ResourceId> {
        self.execution_identities.iter()
    }

    pub(crate) fn skipped_retirements(&self) -> &[SkippedRetirement] {
        &self.skipped_retirements
    }

    pub(crate) fn into_state(self) -> StateFile {
        self.state
    }
}

impl<S: Clone> ApplyStateSaveInputs<S> {
    pub(crate) fn build_state(
        &self,
        mut state: StateFile,
        result: &ExecutionResult<S>,
    ) -> Result<PostWritebackState, AppError> {
        #[allow(clippy::iter_over_hash_type)]
        // commutative: evidence is indexed by routed identity into an ordered map
        let recovery_missing = MissingStateRetirements::from_recovery(
            result.recovery_reads.values().filter(|read| {
                !result.applied_states.contains_key(read.id())
                    && !result.failed_refreshes.contains(read.id())
            }),
            self.recovery_state.as_ref(),
        );
        state.apply_name_override_cleanup(&self.name_override_cleanup);
        let mut state = build_state_after_apply_with_comparisons(
            ApplyStateSave {
                state_file: state,
                sorted_resources: &self.sorted_resources,
                runtime_synthesized_resources: &result.runtime_synthesized_resources,
                managed_current: &result.managed_current,
                applied_states: &result.applied_states,
                plan: &self.plan,
                successfully_deleted: &result.successfully_deleted,
                failed_refreshes: &result.failed_refreshes,
                schemas: &self.schemas,
            },
            self.planned_secret_hashes.as_ref(),
            &self.comparisons,
            self.references.as_ref(),
            &result.replacement_writeback,
            self.final_desired.as_ref(),
            &self.removals,
        )?;
        let skipped_retirements = recovery_missing.retire_in(&mut state);
        state.apply_name_override_cleanup(&self.name_override_cleanup);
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
        Ok(PostWritebackState {
            state,
            execution_identities,
            skipped_retirements,
        })
    }
}
