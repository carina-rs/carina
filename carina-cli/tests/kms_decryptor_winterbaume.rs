//! Integration tests for `carina-cli`'s KMS decryptor against an
//! in-process AWS mock (`winterbaume`, library mode).
//!
//! The decryptor is the closure `create_provider_context` builds for
//! `ProviderContext.decryptor` — it powers the DSL `decrypt("…")`
//! built-in by calling AWS KMS. `carina-core`'s
//! `parse_decrypt_uses_config_decryptor` already proves the parser
//! invokes whatever decryptor it is given, but the decryptor *that
//! carina-cli actually ships* (the one that talks to KMS) has had no
//! coverage. These tests fill that gap by injecting a winterbaume-backed
//! `aws_sdk_kms::Client` into `build_kms_decryptor` and exercising the
//! real base64 → `KMS:Decrypt` → UTF-8 path with no real AWS and no
//! external process (#3227).
//!
//! The #3920 directory fixture also drives the public CLI command paths with
//! that injected client. Its literal tag value calls `decrypt` directly, as
//! permitted by the #4589 authored-position rules.
//!
//! KeyId coverage: `decrypt_one`'s `Some(key)` branch (the optional
//! `KeyId` argument) is exercised in
//! `decryptor_rejects_wrong_key_id_with_incorrect_key_exception` —
//! `winterbaume-kms` 0.2.1 validates the request-side `KeyId` against
//! the ciphertext header and surfaces `IncorrectKeyException`, matching
//! the documented AWS behaviour.

use aws_sdk_kms::Client;
use aws_sdk_kms::primitives::Blob;
use base64::Engine;
use carina_cli::kms::build_kms_decryptor;
use winterbaume_core::MockAws;
use winterbaume_kms::KmsService;

const TEST_REGION: &str = "us-east-1";
const TEST_PLAINTEXT: &[u8] = b"hello carina kms decryptor";

/// Build an `aws_sdk_kms::Client` wired to a fresh in-process winterbaume
/// KMS service. Each call gets an isolated mock with empty state.
async fn mock_kms_client() -> Client {
    let mock = MockAws::builder().with_service(KmsService::new()).build();
    let sdk_config = mock.sdk_config(TEST_REGION).await;
    Client::new(&sdk_config)
}

/// Create a key in the mock and encrypt `plaintext` with it, returning
/// the base64-encoded ciphertext blob the way carina's `decrypt(...)`
/// built-in receives it from the user (`.crn` literals are already
/// base64-encoded).
async fn seed_ciphertext_base64(client: &Client, plaintext: &[u8]) -> String {
    let key = client
        .create_key()
        .send()
        .await
        .expect("create_key should succeed");
    let key_id = key.key_metadata().unwrap().key_id();

    let resp = client
        .encrypt()
        .key_id(key_id)
        .plaintext(Blob::new(plaintext.to_vec()))
        .send()
        .await
        .expect("encrypt should succeed");
    let ciphertext = resp
        .ciphertext_blob()
        .expect("encrypt response should carry a ciphertext blob");

    base64::engine::general_purpose::STANDARD.encode(ciphertext.as_ref())
}

struct DecryptProject {
    directory: tempfile::TempDir,
    runtime: carina_cli::test_support::TestCommandRuntime,
    context: carina_core::parser::ProviderContext,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl DecryptProject {
    async fn new() -> Self {
        let client = mock_kms_client().await;
        let ciphertext = seed_ciphertext_base64(&client, TEST_PLAINTEXT).await;
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("providers.crn"), "provider mock {}\n").unwrap();
        std::fs::write(
            directory.path().join("main.crn"),
            format!(
                "let encrypted = '{ciphertext}'\n\
                 mock.test.resource {{\n\
                   name = 'decrypt-test'\n\
                   tags = {{ Name = 'decrypt-test', DecryptedTag = decrypt(encrypted) }}\n\
                 }}\n"
            ),
        )
        .unwrap();
        carina_state::BackendLock::local_default()
            .save(&carina_core::paths::ResolvedPath::new(directory.path()).unwrap())
            .unwrap();
        let runtime = carina_cli::test_support::TestCommandRuntime::new();
        let mut context = carina_core::parser::ProviderContext::new(runtime.environment().clone());
        let decryptor = build_kms_decryptor(client);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let decrypt_calls = calls.clone();
        context.decryptor = Some(std::sync::Arc::new(move |ciphertext, key| {
            decrypt_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            decryptor(ciphertext, key)
        }));
        Self {
            directory,
            runtime,
            context,
            calls,
        }
    }

    fn path(&self) -> &std::path::Path {
        self.directory.path()
    }

    fn plan_path(&self) -> std::path::PathBuf {
        self.path().join("plan.json")
    }

    async fn plan(&self) -> Result<bool, Box<carina_cli::error::AppError>> {
        let started = std::time::Instant::now();
        let result = carina_cli::commands::plan::run_plan(
            &self.runtime,
            self.path(),
            Some(&self.plan_path()),
            None,
            None,
            carina_cli::DetailLevel::Full,
            false,
            true,
            false,
            false,
            false,
            &self.context,
        )
        .await;
        eprintln!(
            "CLI plan elapsed: {:?}; mock KMS decrypt calls: {}",
            started.elapsed(),
            self.calls.load(std::sync::atomic::Ordering::Relaxed)
        );
        result.map_err(Box::new)
    }

    fn assert_decrypted(&self) {
        let calls = self.calls.load(std::sync::atomic::Ordering::Relaxed);
        eprintln!("CLI mock KMS decrypt calls: {calls}");
        assert!(calls > 0, "CLI must actually invoke the mock KMS decryptor");
    }

    fn assert_redacted_file(&self, path: &std::path::Path) {
        let contents = std::fs::read_to_string(path).unwrap();
        assert!(
            contents.contains("DecryptedTag"),
            "output must include the tag"
        );
        assert!(
            !contents.contains(std::str::from_utf8(TEST_PLAINTEXT).unwrap()),
            "output must redact the decrypted plaintext"
        );
    }
}

fn assert_success(operation: &str, result: Result<(), carina_cli::error::AppError>) {
    assert!(
        result.is_ok(),
        "{operation} must retain the injected KMS decryptor: {}",
        result
            .as_ref()
            .err()
            .map(|error| carina_cli::error::format_error_with_source_chain(error))
            .unwrap_or_default()
    );
}

struct AwsccVpcFactory {
    provider: carina_provider_mock::ConfiguredBuiltinMock,
    decrypt_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl carina_core::provider::ProviderFactory for AwsccVpcFactory {
    fn name(&self) -> &str {
        "awscc"
    }

    fn display_name(&self) -> &str {
        "AWSCC VPC fixture backed by the in-process mock"
    }

    fn validate_config(
        &self,
        _: &carina_core::provider::CanonicalProviderConfigAttributes,
        _: &carina_core::provider::ProviderValidationInputs,
    ) -> carina_core::provider::ProviderResult<()> {
        Ok(())
    }

    fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
        use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema};

        vec![
            ResourceSchema::new("ec2.Vpc")
                .attribute(
                    AttributeSchema::optional("cidr_block", AttributeType::string())
                        .create_only()
                        .build(),
                )
                .attribute(
                    AttributeSchema::optional(
                        "tags",
                        AttributeType::map_with_key(
                            AttributeType::refined_string(
                                None,
                                None,
                                Some((None, Some(128))),
                                None,
                            ),
                            AttributeType::refined_string(
                                None,
                                None,
                                Some((None, Some(256))),
                                None,
                            ),
                        ),
                    )
                    .build(),
                )
                .attribute(
                    AttributeSchema::provider_populated("vpc_id", AttributeType::string()).build(),
                )
                .with_coexisting_replacement()
                .validate()
                .unwrap(),
        ]
    }

    fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
        use carina_core::schema::{
            AttributeType, TypeIdentity, ValidatedConfigSchema, ValidatedProviderSchemaWitness,
        };

        eprintln!(
            "mock KMS decrypt calls at provider schema discovery: {}",
            self.decrypt_calls
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        let config = ValidatedConfigSchema::validate(std::collections::BTreeMap::from([(
            "region".into(),
            AttributeType::enum_(
                TypeIdentity::from_dotted("awscc.Region"),
                Some(vec!["ap-northeast-1".into()]),
                vec![("ap-northeast-1".into(), "ap_northeast_1".into())],
                None,
                None,
            ),
        )]))
        .unwrap();
        ValidatedProviderSchemaWitness::new(self.schemas(), config, Default::default(), Vec::new())
            .unwrap()
    }

    fn create_provider(
        &self,
        _: &carina_core::provider::ProviderSession,
        _: carina_core::provider::InitializeOutcomeMint,
    ) -> carina_core::provider::BoxFuture<
        '_,
        carina_core::provider::ProviderResult<carina_core::provider::ProviderInitialization>,
    > {
        let provider = self.provider.create_provider();
        Box::pin(async move {
            Ok(carina_core::provider::InitializeOutcome::unavailable()
                .with_provider(Box::new(provider)))
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_decrypts_awscc_vpc_literal_tag_with_native_factory() {
    let project = DecryptProject::new().await;
    std::fs::write(
        project.path().join("providers.crn"),
        "provider awscc { region = awscc.Region.ap_northeast_1 }\n",
    )
    .unwrap();
    let main_path = project.path().join("main.crn");
    let main = std::fs::read_to_string(&main_path)
        .unwrap()
        .replace("mock.test.resource", "awscc.ec2.Vpc")
        .replace("name = 'decrypt-test'", "cidr_block = '10.0.0.0/16'");
    std::fs::write(main_path, main).unwrap();
    let factory = AwsccVpcFactory {
        provider: carina_provider_mock::ConfiguredBuiltinMock::new(
            Default::default(),
            carina_provider_mock::MockScope::memory(),
        ),
        decrypt_calls: project.calls.clone(),
    };
    let started = std::time::Instant::now();
    let result = carina_cli::test_support::run_plan_with_context_and_factories(
        &project.runtime,
        project.path(),
        carina_cli::wiring::LoadedProviderFactory::for_test(vec![Box::new(factory)]),
        &project.context,
        carina_cli::DetailLevel::Full,
        true,
    )
    .await;
    eprintln!(
        "AWSCC-shaped CLI plan elapsed: {:?}; mock KMS decrypt calls: {}",
        started.elapsed(),
        project.calls.load(std::sync::atomic::Ordering::Relaxed)
    );
    assert!(
        result.as_ref().is_ok_and(|has_changes| *has_changes),
        "AWSCC-shaped plan must retain the injected KMS decryptor: {}",
        result
            .as_ref()
            .err()
            .map(|error| carina_cli::error::format_error_with_source_chain(error))
            .unwrap_or_default()
    );
    project.assert_decrypted();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_decrypts_literal_tag_from_multifile_configuration() {
    let project = DecryptProject::new().await;
    let result = project.plan().await;
    assert!(
        result.as_ref().is_ok_and(|has_changes| *has_changes),
        "plan must retain the injected KMS decryptor: {}",
        result
            .as_ref()
            .err()
            .map(|error| carina_cli::error::format_error_with_source_chain(error.as_ref()))
            .unwrap_or_default()
    );
    project.assert_decrypted();
    project.assert_redacted_file(&project.plan_path());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validate_decrypts_literal_tag_from_multifile_configuration() {
    let project = DecryptProject::new().await;
    let report = carina_cli::commands::validate::collect_validate(
        Ok(&project.runtime),
        project.path(),
        Some(&project.context),
    );
    assert_eq!(
        carina_cli::commands::validate::render_validate(
            &report,
            false,
            carina_cli::output_style::ColorMode::Plain,
        ),
        0,
        "validate must retain the injected KMS decryptor"
    );
    project.assert_decrypted();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_does_not_report_missing_decryptor_for_configured_kms_failure() {
    let mut project = DecryptProject::new().await;
    // A fresh KMS realm does not contain the key that encrypted this fixture.
    let decryptor = build_kms_decryptor(mock_kms_client().await);
    let calls = project.calls.clone();
    project.context.decryptor = Some(std::sync::Arc::new(move |ciphertext, key| {
        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        decryptor(ciphertext, key)
    }));
    let error = project
        .plan()
        .await
        .expect_err("KMS must reject the missing key");
    let rendered = carina_cli::error::format_error_with_source_chain(error.as_ref());
    eprintln!("configured KMS failure: {rendered}");
    assert!(
        !rendered.contains("requires a configured provider"),
        "a configured decryptor's KMS failure must not become a missing-decryptor error"
    );
    project.assert_decrypted();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_apply_decrypts_literal_tag_from_multifile_configuration() {
    let project = DecryptProject::new().await;
    let directory = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
    assert_success(
        "live apply",
        carina_cli::commands::apply::run_apply(
            &project.runtime,
            &directory,
            project.path(),
            true,
            true,
            carina_cli::DEFAULT_PARALLELISM,
            false,
            &project.context,
            carina_core::shutdown::ShutdownToken::running(),
        )
        .await,
    );
    project.assert_decrypted();
    project.assert_redacted_file(&project.path().join("carina.state.json"));
    assert!(
        !project.plan().await.unwrap(),
        "plan after live apply must be idempotent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_apply_refresh_and_destroy_use_multifile_decrypt_configuration() {
    let project = DecryptProject::new().await;
    assert!(project.plan().await.unwrap());
    let plan = carina_core::paths::ResolvedPath::new(project.plan_path()).unwrap();
    assert_success(
        "saved apply",
        carina_cli::commands::apply::run_apply_from_plan(
            &project.runtime,
            &plan,
            &project.plan_path(),
            true,
            true,
            carina_cli::DEFAULT_PARALLELISM,
            false,
            &project.context,
            carina_core::shutdown::ShutdownToken::running(),
        )
        .await,
    );
    project.assert_redacted_file(&project.path().join("carina.state.json"));
    assert!(
        !project.plan().await.unwrap(),
        "plan after saved apply must be idempotent"
    );
    assert_success(
        "state refresh",
        carina_cli::commands::state::run_state_refresh(
            &project.runtime,
            project.path(),
            true,
            &project.context,
            carina_core::shutdown::ShutdownToken::running(),
        )
        .await,
    );
    project.assert_redacted_file(&project.path().join("carina.state.json"));
    assert_success(
        "destroy",
        carina_cli::commands::destroy::run_destroy(
            &project.runtime,
            project.path(),
            true,
            true,
            true,
            false,
            carina_cli::DEFAULT_PARALLELISM,
            &project.context,
            carina_core::shutdown::ShutdownToken::running(),
        )
        .await,
    );
    let state: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(project.path().join("carina.state.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state["resources"].as_array().unwrap().len(), 0);
    project.assert_decrypted();
}

#[tokio::test(flavor = "multi_thread")]
async fn decryptor_round_trips_base64_ciphertext_through_kms() {
    let client = mock_kms_client().await;
    let ciphertext_b64 = seed_ciphertext_base64(&client, TEST_PLAINTEXT).await;

    let decryptor = build_kms_decryptor(client);

    let plaintext = decryptor(&ciphertext_b64, None).expect("decryptor must succeed");
    assert_eq!(
        plaintext.as_bytes(),
        TEST_PLAINTEXT,
        "decryptor must return the original plaintext bytes",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn decryptor_round_trips_with_matching_key_id() {
    // `Some(key)` branch, matching ciphertext key: real KMS accepts the
    // request and `decrypt_one` returns the plaintext. Without this case
    // a no-op `Some` branch (e.g. one that silently ignored the argument)
    // would not be caught by the `None` happy-path test.
    let client = mock_kms_client().await;
    let key = client.create_key().send().await.expect("create_key");
    let key_id = key.key_metadata().unwrap().key_id().to_string();

    let enc = client
        .encrypt()
        .key_id(&key_id)
        .plaintext(Blob::new(TEST_PLAINTEXT.to_vec()))
        .send()
        .await
        .expect("encrypt");
    let ciphertext_b64 =
        base64::engine::general_purpose::STANDARD.encode(enc.ciphertext_blob().unwrap().as_ref());

    let decryptor = build_kms_decryptor(client);

    let plaintext = decryptor(&ciphertext_b64, Some(&key_id))
        .expect("decryptor must succeed when KeyId matches the ciphertext");
    assert_eq!(plaintext.as_bytes(), TEST_PLAINTEXT);
}

#[tokio::test(flavor = "multi_thread")]
async fn decryptor_rejects_wrong_key_id_with_incorrect_key_exception() {
    // `Some(key)` branch, mismatched ciphertext key: real KMS returns
    // `IncorrectKeyException` per the `KMS:Decrypt` API docs. winterbaume
    // 0.2.1 enforces the same. The decryptor must propagate this as a
    // `decrypt(): KMS decrypt failed:` error rather than silently
    // returning the wrong-key plaintext.
    let client = mock_kms_client().await;
    let key_a = client.create_key().send().await.expect("create_key a");
    let key_a_id = key_a.key_metadata().unwrap().key_id().to_string();
    let key_b = client.create_key().send().await.expect("create_key b");
    let key_b_id = key_b.key_metadata().unwrap().key_id().to_string();

    let enc = client
        .encrypt()
        .key_id(&key_a_id)
        .plaintext(Blob::new(TEST_PLAINTEXT.to_vec()))
        .send()
        .await
        .expect("encrypt under key_a");
    let ciphertext_b64 =
        base64::engine::general_purpose::STANDARD.encode(enc.ciphertext_blob().unwrap().as_ref());

    let decryptor = build_kms_decryptor(client);

    let err = decryptor(&ciphertext_b64, Some(&key_b_id))
        .expect_err("decrypt with a KeyId that does not match the ciphertext must fail");
    assert!(
        err.starts_with("decrypt(): KMS decrypt failed:"),
        "wrong-KeyId failure must be surfaced via the KMS error label, got: {err}",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn decryptor_rejects_invalid_base64_with_named_error() {
    // Base64 decoding happens before any KMS call, so an invalid blob
    // surfaces as a base64-flavoured error string. This asserts the
    // error shape (`decrypt():` prefix + `base64` mention); it does not
    // independently observe that the KMS client was never invoked —
    // that follows from `decrypt_one`'s straight-line code (decode → send).
    let client = mock_kms_client().await;
    let decryptor = build_kms_decryptor(client);

    let err = decryptor("not%%%base64!", None)
        .expect_err("invalid base64 must surface as a decryptor error");
    assert!(
        err.starts_with("decrypt():"),
        "error message must be prefixed with the `decrypt():` builtin label, got: {err}",
    );
    assert!(
        err.contains("base64"),
        "error message must mention base64, got: {err}",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn decryptor_surfaces_kms_failure_for_valid_base64_garbage() {
    // A blob that is syntactically valid base64 but is not a real KMS
    // ciphertext reaches the KMS:Decrypt call and is rejected there.
    // This is the path the happy-path test cannot isolate — it proves
    // the closure actually invokes the SDK rather than short-circuiting.
    let client = mock_kms_client().await;
    let garbage_b64 = base64::engine::general_purpose::STANDARD.encode(b"not a real ciphertext");
    let decryptor = build_kms_decryptor(client);

    let err = decryptor(&garbage_b64, None)
        .expect_err("KMS must reject a non-ciphertext blob even though base64 parses");
    assert!(
        err.starts_with("decrypt(): KMS decrypt failed:"),
        "error message must be prefixed with the `decrypt(): KMS decrypt failed:` label, got: {err}",
    );
}
