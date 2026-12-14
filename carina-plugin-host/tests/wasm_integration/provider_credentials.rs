use super::*;
use carina_core::provider::ProviderBoundary;
use carina_core::provider_text::present_event;

async fn secret_session(
    region: &str,
) -> (
    carina_core::provider::HostResult<carina_core::provider::InitializedProvider>,
    Vec<carina_core::provider_text::BoundProviderEvent>,
) {
    let wasm = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target/wasm32-wasip2/debug/carina-provider-mock-http-secret-explicit.wasm");
    let (factory, _cache) =
        load_http_factory_with_name_and_class(&wasm, "acme", ProviderTrustClass::Untrusted).await;
    let context = carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::new(
        [("FOO_TOKEN".into(), "tok-PLAINTEXT-123".into())],
    ))
    .with_config_schema("acme", factory.schema_witness().config().clone());
    let parsed = carina_core::parser::parse_file_and_resolve(
        &format!("provider acme {{ api_token = env(\"FOO_TOKEN\") region = \"{region}\" }}"),
        std::path::Path::new("providers.crn"),
        &context,
    )
    .unwrap()
    .into_expanded(&carina_core::schema::SchemaRegistry::new(), &context)
    .unwrap();
    let configs =
        carina_core::validation::deferred_types::with_session_for_test(&context, |session| {
            carina_core::parser::ResolvedProviderConfigs::resolve_with_remote(
                &parsed,
                &carina_core::upstream_exports::remote_bindings_for_test(Default::default()),
                session,
                &carina_core::parser::PreReadProviderSecrets::new([]),
            )
        })
        .unwrap();
    let config = carina_core::executor::prepare_provider_ready_config(
        &factory,
        configs.iter().next().unwrap(),
    )
    .unwrap();
    let (session, events) = carina_core::test_utils::provider_text::captured_session(
        carina_core::provider::ProviderPlan::state_only().test_session_builder(
            "acme",
            None,
            Some(&config),
        ),
    );
    let result = ProviderBoundary::initialize_for_test(&factory, &session).await;
    let events = std::mem::take(&mut *events.lock().unwrap());
    (result, events)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authored_secret_reaches_initialize_as_string_without_guest_env() {
    let (result, events) = secret_session("public-region").await;
    let _initialized = result.unwrap_or_else(|error| panic!("{error}"));
    assert!(!events.is_empty());
    for event in events {
        let text = present_event(&event).to_string();
        assert!(!text.contains("tok-PLAINTEXT-123"), "{text}");
        assert!(text.contains("(secret)"), "{text}");
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unregistered_config_secret_masks_initialize_warning_and_error() {
    let (result, events) = secret_session("init_error").await;
    let text = result
        .err()
        .expect("fixture must reject initialization")
        .to_string();
    assert!(text.contains("(secret)"), "{text}");
    assert!(!text.contains("tok-PLAINTEXT-123"), "{text}");
    for event in events {
        assert!(
            !present_event(&event)
                .to_string()
                .contains("tok-PLAINTEXT-123")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_host_guest_secret_registration_is_idempotent() {
    let (result, events) = secret_session("register_secret").await;
    let _initialized = result.unwrap_or_else(|error| panic!("{error}"));
    let text = events
        .iter()
        .map(|event| present_event(event).to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("registered config secret=(secret)"), "{text}");
    assert!(!text.contains("tok-PLAINTEXT-123"), "{text}");
}
