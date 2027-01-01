use super::EffectFailureKind;
use crate::effect::{
    ImportIdentifierError, applied_import_identifier, require_import_value,
    resolve_import_identifier,
};
use crate::managed_read::read_managed_resource;
use crate::provider::HostProvider;
use crate::provider_call_time::{ProviderCallTime, measure};
use crate::resource::knowledge::KnowledgeContext;
use crate::resource::{
    AbsoluteBindingAddress, DiagnosticScope, ResolvedResourceId, SnapshotState, Value,
};
use crate::shutdown::{CleanupInterrupted, LoopShutdownPhase, LoopStep, ShutdownToken};

/// The result of importing one resource, before the caller publishes its state.
#[derive(Debug)]
pub(super) enum ImportOutcome {
    Imported(SnapshotState),
    Failed(EffectFailureKind),
    Interrupted,
}

/// Validate a plan's import identifier, then read the existing resource.
///
/// `on_read` receives the redacted identifier display after validation and just
/// before dispatch, so callers retain ownership of progress output. Graceful
/// shutdown prevents dispatch; cleanup priority may abandon an in-flight read.
#[cfg(test)]
pub(super) async fn execute_import(
    id: &ResolvedResourceId,
    identifier: &Value,
    provider: &dyn HostProvider,
    shutdown: &ShutdownToken,
    on_read: impl FnOnce(&str),
) -> ImportOutcome {
    execute_import_timed(id, identifier, provider, shutdown, on_read)
        .await
        .0
}

pub(super) async fn execute_import_timed(
    id: &ResolvedResourceId,
    identifier: &Value,
    provider: &dyn HostProvider,
    shutdown: &ShutdownToken,
    on_read: impl FnOnce(&str),
) -> (ImportOutcome, ProviderCallTime) {
    let cleanup_loop = shutdown.cleanup_aware_loop();
    let cleanup_wait = match cleanup_loop.step() {
        LoopStep::Continue(wait) if matches!(wait.phase(), LoopShutdownPhase::Running) => wait,
        LoopStep::Continue(_) | LoopStep::Abandon => {
            return (ImportOutcome::Interrupted, ProviderCallTime::not_called());
        }
    };

    // Resolving newly published bindings here would bypass the plan's
    // identifier comparisons with resources being deleted.
    let identifier_proof = match identifier
        .knowledge(&KnowledgeContext::validation())
        .map(|proof| proof.into_classification())
        .map_err(ImportIdentifierError::knowledge_failure)
        .and_then(require_import_value)
        .and_then(|known| resolve_import_identifier(&known))
    {
        Ok(known) => known,
        Err(error) => {
            return (
                ImportOutcome::Failed(EffectFailureKind::execution_with_context(
                    format!("Import failed for {id}"),
                    error,
                )),
                ProviderCallTime::not_called(),
            );
        }
    };
    let applied_identifier = match applied_import_identifier(&identifier_proof) {
        Ok(identifier) => identifier,
        Err(error) => {
            return (
                ImportOutcome::Failed(EffectFailureKind::execution_with_context(
                    format!(
                        "Import failed for {id}: invalid provider identifier. Set import.id to the non-empty identifier used by the provider."
                    ),
                    error,
                )),
                ProviderCallTime::not_called(),
            );
        }
    };
    let identifier_display = if crate::value::contains_secret(identifier) {
        DiagnosticScope::Secret
            .path::<AbsoluteBindingAddress>(None)
            .to_dot_string()
    } else {
        applied_identifier.as_str().to_owned()
    };
    on_read(&identifier_display);

    let read = measure(read_managed_resource(provider, id, &applied_identifier));
    let (observation, duration) = match cleanup_wait.until_cleanup_priority(read).await {
        CleanupInterrupted::Completed(result) => result,
        CleanupInterrupted::Abandoned => {
            return (ImportOutcome::Interrupted, ProviderCallTime::not_called());
        }
    };
    let observation = match observation {
        Ok(observation) => observation,
        Err(error) => {
            return (
                ImportOutcome::Failed(EffectFailureKind::provider_with_context(
                    format!("Import failed for {id}"),
                    error,
                )),
                duration,
            );
        }
    };
    let state = match observation.into_present_or_else(|source| match source {
        Some(error) => {
            EffectFailureKind::provider_with_context(format!("Import failed for {id}"), error)
        }
        None => EffectFailureKind::message(format!(
            "Import failed: resource {id} with id {identifier_display} not found"
        )),
    }) {
        Ok(state) => state,
        Err(failure) => return (ImportOutcome::Failed(failure), duration),
    };
    if &state.id != id.as_inner() {
        return (
            ImportOutcome::Failed(EffectFailureKind::message(format!(
                "provider returned import outcome for {} instead of {id}",
                state.id,
            ))),
            duration,
        );
    }
    (ImportOutcome::Imported(state.to_snapshot()), duration)
}
