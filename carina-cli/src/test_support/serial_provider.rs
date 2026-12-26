use carina_core::provider::*;
use carina_core::provider_call_time::while_waiting_for_instance;
use carina_core::resource::{ResourceId, State};
use std::time::Duration;

/// Model a guest instance queue with logical provider work.
#[derive(Default)]
pub(crate) struct SerialProvider(tokio::sync::Mutex<()>);

impl Provider for SerialProvider {
    fn name(&self) -> &str {
        "mock"
    }

    fn read(
        &self,
        id: &ResourceId,
        _: &AppliedIdentifier,
        _: ReadRequest,
    ) -> BoxFuture<'_, ProviderResult<ReadOutcome>> {
        let id = id.clone();
        Box::pin(async move {
            let _guard = while_waiting_for_instance(self.0.lock()).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(ReadOutcome::not_found(id))
        })
    }

    fn read_data_source(
        &self,
        _: &ProviderReadyDataSource,
    ) -> BoxFuture<'_, ProviderResult<State>> {
        unreachable!()
    }

    fn create(
        &self,
        _: &ResourceId,
        _: CreateRequest,
        _: CreateAttempt,
    ) -> BoxFuture<'_, Result<CreateOutcome, CreateFailure>> {
        unreachable!()
    }

    fn resume_create(
        &self,
        _: ResumeCreateRequest,
    ) -> BoxFuture<'_, Result<ResumeOutcome, ResumeFailure>> {
        unreachable!()
    }

    fn update(
        &self,
        _: &ResourceId,
        _: &AppliedIdentifier,
        _: UpdateRequest,
        _: UpdateAttempt,
    ) -> BoxFuture<'_, ProviderResult<UpdateOutcome>> {
        unreachable!()
    }

    fn delete(&self, _: DeleteAttempt) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async {
            let _guard = while_waiting_for_instance(self.0.lock()).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(())
        })
    }
}
