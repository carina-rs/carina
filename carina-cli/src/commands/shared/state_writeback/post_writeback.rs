use super::{
    AppError, ApplyStateSave, ApplyStateSaveInputs, ExecutionResult, StateFile,
    build_state_after_apply_with_comparisons,
};

/// State rebuilt from execution outcomes, ready for post-apply observation.
///
/// The field is private to this module and only `build_state` constructs it.
/// There is no mutable accessor or conversion from `StateFile`: a pre-apply
/// state cannot be passed to execution export resolution. Consuming the witness
/// releases the state for export materialization and persistence.
pub(crate) struct PostWritebackState {
    state: StateFile,
}

impl PostWritebackState {
    pub(crate) fn state(&self) -> &StateFile {
        &self.state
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
        )?;
        state.apply_name_override_cleanup(&self.name_override_cleanup);
        Ok(PostWritebackState { state })
    }
}
