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
use carina_core::provider::NoopNormalizer;
use carina_core::resource::{ConcreteValue, ResolvedResource, Resource, Value};
use carina_core::schema::SchemaRegistry;
use carina_provider_mock::{
    ConfiguredBuiltinMock, CreateEntrySnapshot, MockBehavior, MockObservations, MockScope,
};

#[derive(Clone, Copy)]
enum RecordWriteCase {
    Matching,
    LockLost,
    StopDuringWrite,
    BuildFailure,
}

async fn exercise_real_record_write(case: RecordWriteCase) {
    let lose_lock = matches!(case, RecordWriteCase::LockLost);
    let stop_during_write = matches!(case, RecordWriteCase::StopDuringWrite);
    let fail_build = matches!(case, RecordWriteCase::BuildFailure);
    let directory = tempfile::tempdir().unwrap();
    let provider_entry = directory.path().join("provider-entered.json");
    let mock = ConfiguredBuiltinMock::new(
        MockBehavior {
            observations: MockObservations {
                create_entry_snapshot: Some(CreateEntrySnapshot {
                    state_path: directory.path().join("absent-state.json"),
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
    let checkpoint = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            biased;
            checkpoint = receiver.recv() => checkpoint.expect("pre-send checkpoint"),
            _ = execution.as_mut() => panic!("create finished before publishing its record"),
        }
    })
    .await
    .expect("pre-send record must reach the saver");
    assert!(matches!(
        checkpoint.applied_states.get(&id),
        Some(Applied::CreateOutcomeUnknown(_))
    ));
    assert!(
        !provider_entry.exists(),
        "waiting for the write cannot enter the provider"
    );
    // Duplicate desired definitions make the real state builder reject its upserts.
    let resources = if fail_build {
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
    let backend = Arc::new(RecordingBackend::slow_first());
    backend.lose_lock.store(lose_lock, Ordering::SeqCst);
    let writer = MidRunStateWriter::unlocked_for_test(backend.clone());
    let mut base = StateFile::new();
    base.insert_export_json_for_test("checkpoint", serde_json::json!(1));
    if fail_build {
        base.serial = 41;
    }
    let fixed = ApplyCheckpointWriter::new(base, writer, inputs);
    if fail_build {
        let initial = fixed.base_state.clone();
        let fixed = Arc::new(fixed);
        let build_failed = Arc::new(tokio::sync::Notify::new());
        let failed_notification = Arc::clone(&build_failed);
        let saver = IncrementalStateSaver::start_with_write(
            initial,
            move |snapshot: Arc<ExecutionCheckpoint>, serial| {
                let fixed = Arc::clone(&fixed);
                let failed_notification = Arc::clone(&failed_notification);
                Box::pin(async move {
                    let error = write_apply_checkpoint(snapshot.as_ref(), fixed.as_ref(), serial)
                        .await
                        .expect_err("duplicate desired definitions must fail the real state build");
                    assert!(
                        crate::error::format_error_with_source_chain(&error)
                            .contains("two upserts")
                    );
                    failed_notification.notify_one();
                    Err(error)
                })
            },
        );
        saver.publisher().send_replace(Some(checkpoint));
        tokio::time::timeout(std::time::Duration::from_secs(5), build_failed.notified())
            .await
            .expect("the checkpoint must fail while building its state");
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), execution.as_mut())
            .await
            .expect("a build error must reject the create record waiter");
        let ExecutionOutcome::Completed(owner) = outcome else {
            panic!("a state build failure is not cancellation")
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
        assert_eq!(backend.attempts.load(Ordering::SeqCst), 0);
        assert_eq!(saver.final_state_base().into_state().serial, 41);
        let final_base = saver.stop(&ShutdownToken::running()).await;
        assert_eq!(final_base.into_state().serial, 41);
        return;
    }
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
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            backend.first_started.notified(),
        )
        .await
        .expect("the checkpoint must be inside the blocked backend write before stopping");
        let (trigger, shutdown) = carina_core::shutdown::testing::shutdown_channel();
        trigger.prioritize_cleanup();
        saver.stop(&shutdown).await;
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), execution.as_mut())
            .await
            .expect("stopping the saver must reject the record wait during a write");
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
        latest_attempted_serial: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let writing = write_apply_checkpoint(checkpoint.as_ref(), &fixed, serial);
    tokio::pin!(writing);
    if lose_lock {
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), writing.as_mut())
            .await
            .unwrap()
            .expect_err("lost lock rejects the create");
        assert_eq!(error.to_string(), "create record write failed");
        let rendered = crate::error::format_error_with_source_chain(&error);
        assert_eq!(
            rendered.matches("create record write failed").count(),
            1,
            "{rendered}"
        );
        assert_eq!(
            rendered.matches("test lock was replaced").count(),
            1,
            "{rendered}"
        );
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        let mut original = false;
        while let Some(error) = source {
            original |= matches!(
                error.downcast_ref::<BackendError>(),
                Some(BackendError::LockNotHeld(_))
            );
            source = error.source();
        }
        assert!(original, "lock loss must survive as a typed source");
        assert!(backend.writes().is_empty());
    } else {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                biased;
                _ = backend.first_started.notified() => {},
                _ = writing.as_mut() => panic!("record write ended before the blocked backend write"),
                _ = execution.as_mut() => panic!("provider ran before the write completed"),
            }
        }).await.expect("backend write must start");
        assert!(!provider_entry.exists());
        assert!(backend.writes().is_empty());
        backend.release_first.add_permits(1);
        writing.as_mut().await.expect("write the matching record");
        assert_eq!(backend.writes(), [1]);
    }
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), execution.as_mut())
        .await
        .expect("write result must settle the executor");
    let ExecutionOutcome::Completed(owner) = outcome else {
        panic!("write rejection is not cancellation")
    };
    let final_checkpoint = owner.finish();
    if lose_lock {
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
        assert!(provider_entry.exists());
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

#[tokio::test(start_paused = true)]
async fn matching_create_record_is_acknowledged_only_after_backend_write() {
    exercise_real_record_write(RecordWriteCase::Matching).await;
}

#[tokio::test(start_paused = true)]
async fn record_write_lock_loss_fails_create_without_dispatch() {
    exercise_real_record_write(RecordWriteCase::LockLost).await;
}

#[tokio::test(start_paused = true)]
async fn stopping_saver_rejects_create_record_waiters_during_a_write() {
    exercise_real_record_write(RecordWriteCase::StopDuringWrite).await;
}

#[tokio::test(start_paused = true)]
async fn state_build_failure_rejects_create_without_dispatch_or_serial_consumption() {
    exercise_real_record_write(RecordWriteCase::BuildFailure).await;
}
