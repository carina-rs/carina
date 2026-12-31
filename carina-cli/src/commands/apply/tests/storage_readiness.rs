use super::*;

#[tokio::test]
async fn storage_readiness_first_signal_exits_without_cleanup_obligation() {
    use carina_core::shutdown::{
        ExitProcess, ShutdownEvents, ShutdownExitReason, ShutdownSignal, Supervised,
        supervise_shutdown_events,
    };
    struct Events(tokio::sync::mpsc::UnboundedReceiver<ShutdownSignal>);
    impl ShutdownEvents for Events {
        async fn recv(&mut self) -> Option<ShutdownSignal> {
            self.0.recv().await
        }
    }
    struct Exit(Arc<std::sync::atomic::AtomicI32>, Arc<tokio::sync::Notify>);
    impl ExitProcess for Exit {
        fn exit(&self, code: i32, message: &str, messages: &mut dyn std::io::Write) {
            let _ = writeln!(messages, "{message}");
            self.0.store(code, Ordering::SeqCst);
            self.1.notify_one();
        }
    }

    let runtime = crate::test_support::TestCommandRuntime::new();
    let temp = tempfile::tempdir().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let code = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let exited = Arc::new(tokio::sync::Notify::new());
    let observer = exited.clone();
    let outcome = supervise_shutdown_events(
        |shutdown| async move {
            let backend = crate::test_support::UnavailableStorageBackend::new("readiness probe")
                .with_shutdown_probe(tx, shutdown.clone(), observer);
            let result = prepare_apply_storage(&runtime, &backend, &shutdown).await;
            drop(result);
        },
        Events(rx),
        Exit(code.clone(), exited),
    )
    .await;
    assert!(matches!(
        outcome,
        Supervised::ExitRequested(ShutdownExitReason::NoCleanupInProgress)
    ));
    assert_eq!(code.load(Ordering::SeqCst), 130);
    assert!(!temp.path().join("carina.state.json").exists());
}

#[tokio::test]
async fn storage_readiness_unavailable_preserves_error_without_state_or_config_writes() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let temp = tempfile::tempdir().unwrap();
    let source = "provider mock {}\nlet bucket = mock.test.resource { name = 'bucket' }\n";
    std::fs::write(temp.path().join("main.crn"), source).unwrap();
    let message = "state storage requires an external repair";
    let backend = crate::test_support::UnavailableStorageBackend::new(message);

    // The command harness resolves an opaque verified backend itself. Exercise
    // its actual readiness match at the first boundary accepting StateBackend.
    let error = prepare_apply_storage(
        &runtime,
        &backend,
        &carina_core::shutdown::testing::shutdown_channel().1,
    )
    .await
    .expect_err("confirmed unavailability must abort apply");

    let AppError::Backend(carina_state::BackendError::Configuration(original)) = error else {
        panic!("unavailability must preserve the backend configuration error")
    };
    assert_eq!(original, message);
    assert_eq!(backend.readiness_calls(), 1);
    assert!(!temp.path().join("carina.state.json").exists());
    assert_eq!(
        std::fs::read_to_string(temp.path().join("main.crn")).unwrap(),
        source
    );
}

#[tokio::test]
async fn state_bucket_apply_pending_migration_keeps_drift_error() {
    for auto_create in [false, true] {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let temp = tempfile::tempdir().unwrap();
        let project = ResolvedPath::new(temp.path()).unwrap();
        let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let locked = carina_core::parser::parse_file(
            &format!(
                "backend s3 {{ bucket = 'state-bucket' key = 'state.json' auto_create = {auto_create} }}"
            ),
            Path::new("backend.crn"),
            &context,
        )
        .unwrap();
        carina_state::BackendLock::for_config(locked.backend.as_ref())
            .unwrap()
            .save(&project)
            .unwrap();
        let backend_source = "backend local { path = 'new-state.json' }\n";
        std::fs::write(temp.path().join("backend.crn"), backend_source).unwrap();
        std::fs::write(temp.path().join("main.crn"), "exports {}\n").unwrap();

        // Apply must reject drift before resolving or probing the locked S3
        // backend, regardless of its existence or auto-create policy.
        let error = run_apply_with_factories_for_test(&runtime, temp.path(), Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(&error, AppError::Config(_)));
        assert!(
            error
                .to_string()
                .contains("Cannot apply without first migrating the state"),
            "unexpected apply error: {error}"
        );
        assert!(!temp.path().join("new-state.json").exists());
        assert_eq!(
            std::fs::read_to_string(temp.path().join("backend.crn")).unwrap(),
            backend_source
        );
    }
}

#[tokio::test]
async fn state_bucket_apply_bootstrap_without_provider_preserves_multifile_configuration() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let temp = tempfile::tempdir().unwrap();
    let project = ResolvedPath::new(temp.path()).unwrap();
    let context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
    let main = "provider mock {}\nlet example = mock.test.resource { name = 'example' }\n";
    let authored = "# Keep backend configuration unchanged.\nbackend s3 { bucket = 'state-bucket' key = 'state.json' auto_create = true }\n";
    std::fs::write(temp.path().join("main.crn"), main).unwrap();
    std::fs::write(temp.path().join("backend.crn"), authored).unwrap();
    let (providers, loaded) = ProviderLoad::load_configuration(
        &runtime,
        &project,
        &context,
        &mut crate::commands::human_provider_notices(runtime.color_mode()),
    )
    .unwrap();
    let settings =
        carina_state::BackendConfig::try_from(loaded.parsed.backend.as_ref().unwrap()).unwrap();
    let validated = providers
        .validate_config_pair(
            loaded.parsed,
            loaded.unresolved_parsed,
            &project,
            false,
            &loaded.duplicate_declarations,
        )
        .unwrap();
    let mock = winterbaume_core::MockAws::builder()
        .with_service(winterbaume_s3::S3Service::new())
        .build();
    let sdk = mock.sdk_config("us-east-1").await;
    let client = aws_sdk_s3::Client::new(&sdk);
    let shutdown = carina_core::shutdown::testing::shutdown_channel().1;
    let backend = carina_state::PublishedBackend::for_test(
        carina_state::s3_backend_for_test(
            client.clone(),
            settings.as_s3().unwrap(),
            "us-east-1".into(),
        )
        .into(),
        &shutdown,
    );
    let preparation = prepare_apply_storage(&runtime, backend.as_ref(), &shutdown)
        .await
        .expect("backend bootstrap must work without an aws provider");
    client
        .head_bucket()
        .bucket("state-bucket")
        .send()
        .await
        .unwrap();
    let response = client
        .get_public_access_block()
        .bucket("state-bucket")
        .send()
        .await
        .unwrap();
    let block = response.public_access_block_configuration().unwrap();
    assert_eq!(block.block_public_acls(), Some(true));
    assert_eq!(block.block_public_policy(), Some(true));
    assert_eq!(block.ignore_public_acls(), Some(true));
    assert_eq!(block.restrict_public_buckets(), Some(true));
    assert_eq!(
        std::fs::read(temp.path().join("backend.crn")).unwrap(),
        authored.as_bytes()
    );
    assert!(
        backend.read_state().await.unwrap().is_none(),
        "bootstrap must not seed state"
    );
    with_state_lock(
        runtime.color_mode(),
        &backend,
        temp.path(),
        true,
        "apply",
        preparation,
        async |lock| {
            Box::pin(run_apply_locked_owned(
                validated,
                true,
                backend.clone(),
                lock,
                &project,
                &context,
                shutdown,
                &cli_observer_factory,
                NonZeroUsize::new(1).unwrap(),
            ))
            .await
        },
    )
    .await
    .unwrap();
    let state = backend
        .read_state()
        .await
        .unwrap()
        .expect("apply must persist mock resource");
    assert!(
        state
            .resources()
            .iter()
            .any(|row| row.resource_type() == "test.resource")
    );
    assert!(
        state
            .resources()
            .iter()
            .all(|row| row.resource_type() != "s3.Bucket")
    );
    assert_eq!(
        std::fs::read(temp.path().join("backend.crn")).unwrap(),
        authored.as_bytes()
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("main.crn")).unwrap(),
        main
    );
}

#[tokio::test]
async fn state_bucket_apply_bootstrap_disabled_rejects_missing_bucket() {
    let runtime = crate::test_support::TestCommandRuntime::new();
    let (backend, requests) = crate::test_support::missing_s3_backend(false).await;
    let shutdown = carina_core::shutdown::testing::shutdown_channel().1;
    let error = prepare_apply_storage(&runtime, backend.as_ref(), &shutdown)
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        AppError::Backend(carina_state::BackendError::AutoCreateDisabled(_))
    ));
    assert_eq!(
        error.to_string(),
        "Backend bucket 'state-bucket' not found and auto_create is disabled. Create the bucket, or set auto_create = true in the backend block."
    );
    assert_eq!(
        requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.method.clone())
            .collect::<Vec<_>>(),
        ["HEAD"]
    );
}
