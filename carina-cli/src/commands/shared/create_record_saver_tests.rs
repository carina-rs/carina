use super::*;
use crate::commands::shared::incremental_state_saver::{
    ApplyCheckpointWriter, StateWriteSerial, write_apply_checkpoint,
};
use crate::commands::shared::state_writeback::ApplyStateSaveInputs;
use carina_core::executor::{
    Applied, ExecutionCheckpoint, ExecutionCheckpointSink, ExecutionOutcome, LiveExecutionInput,
    NoopExecutionObserver, ProviderCheckInputs, execute_live_plan_for_test,
};
use carina_core::plan::Plan;
use carina_core::provider::{HostProvider, NoopNormalizer};
use carina_core::resource::{ConcreteValue, ResolvedResource, Resource, Value};
use carina_core::schema::SchemaRegistry;
use carina_provider_mock::{
    ConfiguredBuiltinMock, CreateEntrySnapshot, MockBehavior, MockObservations, MockScope,
};

#[derive(Clone, Copy)]
enum RecordWriteCase {
    Matching,
    LockLost,
    Stale,
    StopDuringWrite,
    ConflictingAddress,
}

async fn exercise_real_record_write(case: RecordWriteCase) {
    let lose_lock = matches!(case, RecordWriteCase::LockLost);
    let stale = matches!(case, RecordWriteCase::Stale);
    let write_fails = lose_lock || stale;
    let stop_during_write = matches!(case, RecordWriteCase::StopDuringWrite);
    let conflicting_address = matches!(case, RecordWriteCase::ConflictingAddress);
    let directory = tempfile::tempdir().unwrap();
    let provider_entry = directory.path().join("provider-entered.json");
    let state_path = directory.path().join("state.json");
    let mock = ConfiguredBuiltinMock::new(
        MockBehavior {
            observations: MockObservations {
                create_entry_snapshot: Some(CreateEntrySnapshot {
                    state_path: state_path.clone(),
                    snapshot_path: provider_entry.clone(),
                }),
                ..Default::default()
            },
            ..Default::default()
        },
        MockScope::memory(),
    );
    let provider =
        crate::provider_text_fixtures::boundary(mock.create_provider().into_inner_for_test());
    let resource = Resource::with_provider("mock", "test.resource", "app", None)
        .with_attribute("name", Value::Concrete(ConcreteValue::String("one".into())));
    let resource = ResolvedResource::collect_resolved([resource])
        .unwrap()
        .remove(0);
    let id = resource.id.clone();
    let mut plan = Plan::new();
    plan.add(carina_core::effect::Effect::Create(resource.clone()));
    let mut schemas = SchemaRegistry::new();
    for schema in carina_provider_mock::builtin_schemas() {
        schemas.insert("mock", schema);
    }
    let checked = carina_core::input_rules::finalize_plan_for_test(plan.clone())
        .check_inputs(&schemas, &Default::default())
        .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let configs = carina_core::test_utils::resolved_provider_configs(&[]);
    let input = LiveExecutionInput {
        observation_state: std::sync::Arc::new(
            carina_core::value::ObservationState::empty_for_test(),
        ),
        plan: &checked,
        provider_context: carina_core::parser::ProviderContext::new(
            carina_core::EnvironmentSnapshot::empty(),
        ),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: Default::default(),
        managed_current: Default::default(),
        data_source_values: carina_core::data_source_value::ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &configs,
        factories: &[],
        schemas: &schemas,
        parallelism: std::num::NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::new(
            move |checkpoint: Arc<ExecutionCheckpoint>| {
                assert!(sender.send(checkpoint).is_ok());
            },
        ),
    };
    let execution = execute_live_plan_for_test(
        &provider,
        input,
        &NoopExecutionObserver,
        ShutdownToken::running(),
    );
    tokio::pin!(execution);
    let checkpoint = tokio::select! {
        biased;
        checkpoint = receiver.recv() => checkpoint.expect("pre-send checkpoint"),
        _ = execution.as_mut() => panic!("create finished before publishing its record"),
    };
    assert!(matches!(
        checkpoint.applied_states.get(&id),
        Some(Applied::CreateOutcomeUnknown(_))
    ));
    assert!(
        !provider_entry.exists(),
        "waiting for the write cannot enter the provider"
    );
    let resources = if conflicting_address {
        vec![resource.clone(), resource]
    } else {
        vec![resource]
    };
    let inputs = Arc::new(ApplyStateSaveInputs::new_for_test(
        resources,
        plan,
        schemas.clone(),
        None,
        crate::commands::shared::managed_refresh::ApplyStateRemovals::new(
            carina_state::ResolvedRemovedClaims::resolve(&[], None),
            Default::default(),
        ),
    ));
    // Only the fixed inputs are supplied. The saver must build the actual file
    // itself from the same checkpoint whose acknowledgement it will settle.
    let backend = Arc::new(RecordingBackend {
        state_path: Some(state_path),
        ..RecordingBackend::slow_first()
    });
    backend.lose_lock.store(lose_lock, Ordering::SeqCst);
    backend.reject_stale.store(stale, Ordering::SeqCst);
    let writer = MidRunStateWriter::unlocked_for_test(backend.clone());
    let mut base = StateFile::new();
    base.insert_export_json_for_test("checkpoint", serde_json::json!(1));
    if conflicting_address {
        base.serial = 41;
    }
    let fixed = ApplyCheckpointWriter::new(base, writer, inputs);
    if stop_during_write {
        let initial = fixed.base_state.clone();
        let fixed = Arc::new(fixed);
        let saver = IncrementalStateSaver::start_with_write(
            initial,
            move |snapshot: Arc<ExecutionCheckpoint>, serial| {
                let fixed = Arc::clone(&fixed);
                Box::pin(async move {
                    write_apply_checkpoint(snapshot.as_ref(), fixed.as_ref(), serial).await
                })
            },
        );
        saver.publisher().send_replace(Some(checkpoint));
        backend.first_started.notified().await;
        let (trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();
        trigger.prioritize_cleanup();
        saver.stop(&shutdown).await;
        let outcome = execution.as_mut().await;
        let ExecutionOutcome::Completed(owner) = outcome else {
            panic!("saver stop is a write failure")
        };
        let final_checkpoint = owner.finish();
        assert_eq!(
            (
                final_checkpoint.success_count,
                final_checkpoint.failure_count()
            ),
            (0, 1)
        );
        assert!(!final_checkpoint.applied_states.contains_key(&id));
        assert!(!provider_entry.exists());
        assert!(backend.writes().is_empty());
        return;
    }
    let serial = StateWriteSerial {
        latest_attempted_serial: Arc::new(std::sync::atomic::AtomicU64::new(
            fixed.base_state.serial,
        )),
    };
    let writing = write_apply_checkpoint(checkpoint.as_ref(), &fixed, serial);
    tokio::pin!(writing);
    if write_fails {
        let error = writing
            .as_mut()
            .await
            .expect_err("a rejected state write must prevent dispatch");
        assert_eq!(error.to_string(), "create record write failed");
        let rendered = crate::error::format_error_with_source_chain(&error);
        assert_eq!(
            rendered.matches("create record write failed").count(),
            1,
            "{rendered}"
        );
        if stale {
            assert_eq!(
                rendered.matches("State write rejected").count(),
                1,
                "{rendered}"
            );
        } else {
            assert_eq!(
                rendered.matches("test lock was replaced").count(),
                1,
                "{rendered}"
            );
        }
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        let mut original = false;
        while let Some(error) = source {
            original |= match error.downcast_ref::<BackendError>() {
                Some(BackendError::LockNotHeld(_)) => lose_lock,
                Some(BackendError::StaleStateWrite {
                    serial,
                    last_written,
                    ..
                }) => stale && serial < last_written,
                _ => false,
            };
            source = error.source();
        }
        assert!(
            original,
            "the write failure must survive as its original typed source"
        );
        assert!(backend.writes().is_empty());
    } else {
        tokio::select! {
            biased;
            _ = backend.first_started.notified() => {},
            _ = writing.as_mut() => panic!("record write ended before the blocked backend write"),
            _ = execution.as_mut() => panic!("provider ran before the write completed"),
        }
        assert!(!provider_entry.exists());
        assert!(backend.writes().is_empty());
        backend.release_first.add_permits(1);
        writing.as_mut().await.expect("write the matching record");
        assert_eq!(backend.writes(), [1]);
    }
    let outcome = execution.as_mut().await;
    let ExecutionOutcome::Completed(owner) = outcome else {
        panic!("write rejection is not cancellation")
    };
    let final_checkpoint = owner.finish();
    if write_fails {
        assert!(!provider_entry.exists());
        assert_eq!(
            (
                final_checkpoint.success_count,
                final_checkpoint.failure_count()
            ),
            (0, 1)
        );
        assert!(!final_checkpoint.applied_states.contains_key(&id));
    } else {
        let document: StateFile =
            carina_state::load_state(&std::fs::read_to_string(&provider_entry).unwrap()).unwrap();
        let row = document.find_resource_for_id(&id).unwrap();
        let carina_state::CurrentInstance::CreateOutcomeUnknown { unknown } = row.current() else {
            panic!("the provider must observe its own record before it is entered")
        };
        let Some(Applied::CreateOutcomeUnknown(record)) = checkpoint.applied_states.get(&id) else {
            unreachable!()
        };
        assert_eq!(unknown, record);
        assert_eq!(
            backend.serials(),
            [if conflicting_address { 42 } else { 1 }]
        );
        assert_eq!(
            (
                final_checkpoint.success_count,
                final_checkpoint.failure_count()
            ),
            (1, 0)
        );
        assert!(matches!(
            final_checkpoint.applied_states.get(&id),
            Some(Applied::Complete { .. })
        ));
    }
}

#[tokio::test]
async fn matching_create_record_is_acknowledged_only_after_backend_write() {
    exercise_real_record_write(RecordWriteCase::Matching).await;
}

#[tokio::test]
async fn record_write_lock_loss_fails_create_without_dispatch() {
    exercise_real_record_write(RecordWriteCase::LockLost).await;
}

#[tokio::test]
async fn record_write_stale_state_fails_create_without_dispatch() {
    exercise_real_record_write(RecordWriteCase::Stale).await;
}

#[tokio::test]
async fn stopping_saver_rejects_create_record_waiters_during_a_write() {
    exercise_real_record_write(RecordWriteCase::StopDuringWrite).await;
}

#[tokio::test]
async fn conflicting_desired_address_writes_create_record_before_dispatch() {
    exercise_real_record_write(RecordWriteCase::ConflictingAddress).await;
}

async fn row_failure_does_not_confirm_mutations(final_write: bool) {
    let mock = ConfiguredBuiltinMock::new(MockBehavior::default(), MockScope::memory());
    let provider =
        crate::provider_text_fixtures::boundary(mock.create_provider().into_inner_for_test());
    let resource = ResolvedResource::collect_resolved([Resource::with_provider(
        "mock",
        "test.resource",
        "app",
        None,
    )
    .with_attribute("name", Value::Concrete(ConcreteValue::String("one".into())))])
    .unwrap()
    .remove(0);
    let mut plan = Plan::new();
    plan.add(carina_core::effect::Effect::Create(resource.clone()));
    let mut schemas = SchemaRegistry::new();
    for schema in carina_provider_mock::builtin_schemas() {
        schemas.insert("mock", schema);
    }
    let checked = carina_core::input_rules::finalize_plan_for_test(plan.clone())
        .check_inputs(&schemas, &Default::default())
        .unwrap();
    let configs = carina_core::test_utils::resolved_provider_configs(&[]);
    let input = LiveExecutionInput {
        observation_state: Arc::new(carina_core::value::ObservationState::empty_for_test()),
        plan: &checked,
        provider_context: carina_core::parser::ProviderContext::new(
            carina_core::EnvironmentSnapshot::empty(),
        ),
        provider_check_inputs: ProviderCheckInputs::Authored,
        compositions: &[],
        bindings: Default::default(),
        managed_current: Default::default(),
        data_source_values: carina_core::data_source_value::ExecutableDataSourceValues::empty(),
        normalizer: &NoopNormalizer,
        provider_configs: &configs,
        factories: &[],
        schemas: &schemas,
        parallelism: std::num::NonZeroUsize::new(1).unwrap(),
        precompleted_success_count: 0,
        checkpoint_sink: ExecutionCheckpointSink::noop(),
    };
    let ExecutionOutcome::Completed(owner) = execute_live_plan_for_test(
        &provider,
        input,
        &NoopExecutionObserver,
        ShutdownToken::running(),
    )
    .await
    else {
        panic!("fixture execution must finish")
    };
    let checkpoint = owner.finish();
    assert_eq!(checkpoint.success_count, 1);
    let log = provider.mutation_log();
    assert_eq!(log.unsaved().len(), 1);
    let inputs = ApplyStateSaveInputs::new_for_test(
        vec![resource.clone()],
        plan,
        schemas,
        None,
        crate::commands::shared::managed_refresh::ApplyStateRemovals::new(
            carina_state::ResolvedRemovedClaims::resolve(&[], None),
            Default::default(),
        ),
    );
    let mut hooks = crate::runtime::InvocationHooks::default();
    hooks.fail_state_row = Some(resource.id.to_string());
    let inputs = Arc::new(inputs.with_invocation_hooks(&hooks));
    let backend = Arc::new(RecordingBackend::immediate());
    let mut base = StateFile::new();
    base.insert_export_json_for_test("checkpoint", serde_json::json!(1));
    if final_write {
        let lock = crate::commands::shared::lock_heartbeat::StateLock::disabled_for_test();
        let result = inputs
            .build_final_state(
                super::super::FinalStateBase::for_test(Some(base)),
                checkpoint.result(),
            )
            .into_final_write()
            .write(
                crate::output_style::ColorMode::Plain,
                backend.as_ref(),
                lock.as_ref(),
                crate::commands::shared::finalize::StatePersistence::Normal,
                std::path::Path::new("."),
                Ok(Default::default()),
            )
            .await;
        assert!(matches!(
            result,
            Err(crate::error::AppError::StateRecording(_))
        ));
    } else {
        let fixed = ApplyCheckpointWriter::new(
            base,
            MidRunStateWriter::unlocked_for_test(backend.clone()),
            inputs,
        );
        write_apply_checkpoint(
            &checkpoint,
            &fixed,
            StateWriteSerial {
                latest_attempted_serial: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            },
        )
        .await
        .unwrap();
    }
    assert_eq!(
        backend.writes(),
        [1],
        "the backend accepted the incomplete state"
    );
    assert_eq!(
        log.unsaved().len(),
        1,
        "a successful write cannot confirm a failed row"
    );
}

#[tokio::test]
async fn checkpoint_with_a_row_failure_does_not_confirm_its_mark() {
    row_failure_does_not_confirm_mutations(false).await;
}

#[tokio::test]
async fn final_write_with_a_row_failure_does_not_confirm_its_mark() {
    row_failure_does_not_confirm_mutations(true).await;
}
