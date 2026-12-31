use super::{
    AbsoluteBindingAddress, ApplyStateSave, ApplyStateSaveInputs, AssembledState, CheckpointResult,
    DeletedInstanceKey, HashSet, ModuleSource, Resource, ResourceId, StateAssemblyContext,
    StateFile, build_state_after_apply_with_comparisons, execution_resources,
};
use crate::commands::shared::incremental_state_saver::{
    FinalStateBase, FinalStateWrite, MidRunStateWriter, StateWriteSerial,
};
use crate::commands::shared::managed_refresh::{MissingStateRetirements, SkippedRetirement};
use crate::error::AppError;
#[cfg(test)]
use crate::error::StateRowFailure;
use carina_core::resource::NoPlaceholder;

/// Final writeback, outcome identities and resources, including runtime children,
/// from the same execution.
pub(crate) struct PostWritebackState<S = ModuleSource> {
    write: FinalStateWrite,
    execution_identities: HashSet<ResourceId>,
    resources: Vec<Resource<S, NoPlaceholder, AbsoluteBindingAddress, ()>>,
}

impl<S: Clone> PostWritebackState<S> {
    pub(super) fn post_apply_states(
        &self,
        data_source_values: &super::ExecutableDataSourceValues,
    ) -> super::PostApplyStates<S> {
        let observations = super::managed_observations::ManagedObservations::from_saved_state(
            self.write.state(),
            self.resources
                .iter()
                .map(|resource| &resource.id)
                .chain(self.execution_identities.iter()),
        );
        super::PostApplyStates::from_observations(
            &self.resources,
            observations,
            data_source_values.to_values(),
            self.write.state(),
        )
    }

    pub(crate) fn skipped_retirements(&self) -> &[SkippedRetirement] {
        self.write.skipped_retirements()
    }

    pub(crate) fn into_final_write(self) -> FinalStateWrite {
        self.write
    }

    #[cfg(test)]
    pub(crate) fn into_parts(self) -> (StateFile, Vec<StateRowFailure>) {
        self.write.into_parts()
    }

    #[cfg(test)]
    pub(super) fn with_resources_for_test(
        mut self,
        resources: &[Resource<S, NoPlaceholder, AbsoluteBindingAddress, ()>],
    ) -> Self {
        self.resources = resources.to_vec();
        self
    }
}

/// A checkpoint write only. Row failures are rebuilt and reported by the final write.
pub(crate) struct CheckpointState {
    state: StateFile,
    complete: bool,
}

impl CheckpointState {
    pub(crate) async fn write<S>(
        mut self,
        checkpoint: &carina_core::executor::ExecutionCheckpoint<S>,
        writer: &MidRunStateWriter,
        serial: StateWriteSerial,
    ) -> Result<(), AppError> {
        let prepared = serial.assign_to(&mut self.state);
        let written = checkpoint
            .commit(&prepared, |state| writer.write_state(state))
            .await
            .map_err(AppError::Checkpoint)?;
        if self.complete
            && let Some(mark) = checkpoint.mutation_mark()
        {
            mark.confirm(written.receipt());
        }
        Ok(())
    }
}

impl<S: Clone> ApplyStateSaveInputs<S> {
    pub(crate) fn build_final_state(
        &self,
        base: FinalStateBase,
        result: &CheckpointResult<S>,
    ) -> PostWritebackState<S> {
        let write = FinalStateWrite::after_apply(base, self, result);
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
            write,
            execution_identities,
            resources: execution_resources(&self.sorted_resources, result)
                .map(|resource| resource.as_resource().clone())
                .collect(),
        }
    }

    pub(crate) fn build_checkpoint_state(
        &self,
        base: &StateFile,
        result: &CheckpointResult<S>,
    ) -> CheckpointState {
        let (assembled, skipped_retirements) = self.assemble_state(base.clone(), result);
        let complete = !assembled.has_failures() && skipped_retirements.is_empty();
        CheckpointState {
            state: assembled.state,
            complete,
        }
    }

    #[cfg(test)]
    pub(crate) fn build_state(
        &self,
        state: StateFile,
        result: &CheckpointResult<S>,
    ) -> PostWritebackState<S> {
        self.build_final_state(FinalStateBase::for_test(Some(state)), result)
    }

    pub(in crate::commands::shared) fn assemble_state(
        &self,
        mut state: StateFile,
        result: &CheckpointResult<S>,
    ) -> (AssembledState, Vec<SkippedRetirement>) {
        let recording_base = state.clone();
        state.apply_name_override_cleanup(&self.name_override_cleanup);
        let mut assembled = build_state_after_apply_with_comparisons(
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
        let mut failed_addresses = assembled
            .failures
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
        let skipped_retirements = recovery_missing.retire_in(&mut assembled.state);
        let before_cleanup = assembled.state.clone();
        assembled
            .state
            .apply_name_override_cleanup(&self.name_override_cleanup);
        for id in &failed_addresses {
            assembled.state.restore_resource_row(&before_cleanup, id);
        }
        (assembled, skipped_retirements)
    }
}
