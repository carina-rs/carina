use std::path::Path;

use carina_core::executor::CheckpointResult;
use carina_state::{StateBackend, StateFile};

use super::FinalStateBase;
use crate::commands::shared::finalize::StatePersistence;
use crate::commands::shared::lock_heartbeat::{StateLockMode, StateLockRef};
use crate::commands::shared::managed_refresh::SkippedRetirement;
use crate::commands::shared::state_writeback::{
    ApplyStateSaveInputs, AssembledState, SkippedExports,
};
use crate::error::AppError;
use crate::output_style::{ColorMode, Colorize};

/// Final state and every failure retained until the consuming write completes.
pub(crate) struct FinalStateWrite {
    state: AssembledState,
    saver_error: Option<AppError>,
    skipped_retirements: Vec<SkippedRetirement>,
}

impl FinalStateWrite {
    pub(in crate::commands::shared) fn after_apply<S: Clone>(
        base: FinalStateBase,
        inputs: &ApplyStateSaveInputs<S>,
        result: &CheckpointResult<S>,
    ) -> Self {
        let (state, skipped_retirements) = inputs.assemble_state(base.state, result);
        Self {
            state,
            saver_error: base.error,
            skipped_retirements,
        }
    }

    pub(crate) fn from_base(base: FinalStateBase) -> Self {
        Self {
            state: AssembledState::without_failures(base.state),
            saver_error: base.error,
            skipped_retirements: Vec::new(),
        }
    }

    pub(in crate::commands::shared) fn state(&self) -> &StateFile {
        self.state.state()
    }

    pub(crate) fn edit_state<T>(&mut self, edit: impl FnOnce(&mut StateFile) -> T) -> T {
        edit(self.state.state_mut())
    }

    pub(in crate::commands::shared) fn skipped_retirements(&self) -> &[SkippedRetirement] {
        &self.skipped_retirements
    }

    pub(crate) async fn write(
        mut self,
        color_mode: ColorMode,
        backend: &dyn StateBackend,
        lock: StateLockRef<'_>,
        persistence: StatePersistence<'_>,
        project_dir: &Path,
        later: Result<SkippedExports, AppError>,
    ) -> Result<SkippedExports, AppError> {
        // Provider mutations must be durable even when export resolution failed.
        let saved = match lock.mode() {
            StateLockMode::Held(lock) => {
                crate::commands::apply::save_state_locked_after_execute(
                    backend,
                    lock,
                    self.state.state_mut(),
                    persistence,
                )
                .await
            }
            StateLockMode::Disabled(disabled) => {
                crate::commands::apply::save_state_unlocked_after_execute(
                    backend,
                    disabled,
                    self.state.state_mut(),
                    persistence,
                )
                .await
            }
        };
        for skipped in &self.skipped_retirements {
            log::warn!("{skipped}");
        }
        if saved.is_ok() {
            println!(
                "  {} State saved (serial: {})",
                "✓".green(color_mode),
                self.state.state().serial
            );
        }

        let mut errors = Vec::new();
        errors.extend(self.saver_error);
        errors.extend(saved.err());
        let skipped_exports = match later {
            Ok(skipped) => skipped,
            Err(error) => {
                errors.push(error);
                SkippedExports::default()
            }
        };
        if !skipped_exports.is_empty() && (self.state.has_failures() || !errors.is_empty()) {
            errors.push(AppError::Validation(skipped_exports.failure_message()));
        }
        self.state.finish(errors, project_dir)?;
        Ok(skipped_exports)
    }

    #[cfg(test)]
    pub(in crate::commands::shared) fn into_parts(
        self,
    ) -> (StateFile, Vec<crate::error::StateRowFailure>) {
        assert!(
            self.saver_error.is_none(),
            "test helper discarded a saver error"
        );
        self.state.into_parts()
    }
}
