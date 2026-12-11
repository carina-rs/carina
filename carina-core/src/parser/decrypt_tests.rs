use super::*;
use crate::resolver::ResolutionError;
use crate::resource::{ConcreteValue, InsideSecret, PublicValue, Value};
use std::{error::Error, path::Path, sync::Arc};

type Records = Arc<std::sync::Mutex<Vec<String>>>;
thread_local! {
    static LOG_RECORDS: std::cell::RefCell<Option<Records>> = const { std::cell::RefCell::new(None) };
}
struct LogCapture;
impl log::Log for LogCapture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        LOG_RECORDS.with(|records| {
            if let Some(records) = records.borrow().as_ref() {
                records.lock().unwrap().push(record.args().to_string());
            }
        });
    }
    fn flush(&self) {}
}
struct TraceCapture(Records);
impl tracing::field::Visit for TraceCapture {
    fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.lock().unwrap().push(format!("{value:?}"));
    }
}
impl tracing::Subscriber for TraceCapture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        attributes.record(&mut Self(self.0.clone()));
        static NEXT_SPAN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        tracing::span::Id::from_u64(NEXT_SPAN.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        values.record(&mut Self(self.0.clone()));
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut Self(self.0.clone()));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn capture_core_logs(run: impl FnOnce()) {
    static LOGGER: LogCapture = LogCapture;
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        log::set_logger(&LOGGER).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
    });
    let records = Records::default();
    let previous = LOG_RECORDS.with(|logs| logs.replace(Some(records.clone())));
    tracing::subscriber::with_default(TraceCapture(records.clone()), || {
        run();
        log::trace!("public log capture is enabled");
        tracing::trace!("public tracing capture is enabled");
    });
    LOG_RECORDS.with(|logs| logs.replace(previous));
    let records = records.lock().unwrap();
    assert!(
        records
            .iter()
            .any(|message| message.contains("public log capture"))
    );
    assert!(
        records
            .iter()
            .any(|message| message.contains("public tracing capture"))
    );
    assert!(
        !records.iter().any(|message| message.contains("CANARY")),
        "{records:?}"
    );
}

pub(super) const FAILURES: [(DecryptError, &str); 6] = [
    (
        DecryptError::CredentialsUnavailable,
        "decrypt() failed: AWS credentials are not available for KMS",
    ),
    (
        DecryptError::AccessDenied,
        "decrypt() failed: KMS denied access to the key",
    ),
    (
        DecryptError::KeyNotFoundOrDisabled,
        "decrypt() failed: KMS key not found or disabled",
    ),
    (
        DecryptError::InvalidBase64,
        "decrypt() failed: ciphertext is not valid base64",
    ),
    (
        DecryptError::InvalidUtf8,
        "decrypt() failed: the decrypted value is not valid UTF-8",
    ),
    (
        DecryptError::Other,
        "decrypt() failed: KMS request failed (other)",
    ),
];

fn assert_failure(error: &ParseError, expected: DecryptError, message: &str) {
    assert_eq!(error.decrypt_error(), Some(expected));
    assert_eq!(error.to_string(), message);
    assert_eq!(crate::executor::render_error_chain(error), message);
    assert!(error.source().is_none());
    for style in [
        ParseDiagnosticStyle::Machine,
        ParseDiagnosticStyle::Editor,
        ParseDiagnosticStyle::EditorBuffer,
        ParseDiagnosticStyle::Display,
        ParseDiagnosticStyle::ErrorChain { relative_to: None },
    ] {
        let diagnostics = error.diagnostics(None, style);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message(), message);
        assert!(diagnostics[0].range().is_some());
    }
    assert!(!format!("{error:?}").contains("CANARY"));
}

#[test]
fn decrypt_failures_are_closed_source_free_and_survive_parser_redaction() {
    capture_core_logs(|| {
        for (failure, message) in FAILURES {
            assert_eq!(failure.to_string(), message);
            assert_eq!(failure.inside_secret(), failure);
            assert!(failure.source().is_none());
            for attribute in [
                "comment = decrypt('CIPHERTEXT_CANARY', 'KEY_CANARY')",
                "tags = { Name = decrypt('CIPHERTEXT_CANARY', 'KEY_CANARY') }",
            ] {
                let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
                context.decryptor = Some(Arc::new(move |ciphertext, key| {
                    assert_eq!(ciphertext, "CIPHERTEXT_CANARY");
                    assert_eq!(key, Some("KEY_CANARY"));
                    Err(failure)
                }));
                let error = parse_file(
                    &format!("mock.Resource {{\n  {attribute}\n}}"),
                    Path::new("main.crn"),
                    &context,
                )
                .and_then(|mut parsed| resolve_resource_refs_with_config(&mut parsed, &context))
                .unwrap_err();
                assert_failure(&error, failure, message);
                assert_failure(&error.inside_secret_at(99), failure, message);
            }
        }
    });
}

#[test]
fn delayed_decrypt_and_plan_resolution_preserve_all_fixed_failures() {
    capture_core_logs(|| {
        let inventory = parse_syntax_inventory(
            "mock.Resource { comment = decrypt(source.value) }",
            Path::new("main.crn"),
        )
        .unwrap();
        let position = &inventory.syntax().secret_uses().allowed_positions()[0];
        for (failure, message) in FAILURES {
            let mut context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
            context.decryptor = Some(Arc::new(move |ciphertext, _| {
                assert_eq!(ciphertext, "CIPHERTEXT_CANARY");
                Err(failure)
            }));
            let pending = position
                .decrypt(
                    vec![
                        PublicValue::admit(Value::root_resource_ref("source", "value", vec![]))
                            .unwrap(),
                    ],
                    &context,
                )
                .unwrap();
            assert!(pending.is_pending());
            let error = pending
                .resolve(&context, |_| {
                    Ok(Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                        ConcreteValue::String("CIPHERTEXT_CANARY".into()),
                    )])))
                })
                .unwrap_err();
            assert_eq!(error, ResolutionError::Decrypt(failure));
            assert_eq!(error.clone().inside_secret(), error);
            assert_eq!(error.to_string(), message);

            let value = Value::Deferred(crate::resource::DeferredValue::Secret(pending));
            let mut origin = crate::resource::Resource::new(
                "mock.Resource",
                crate::resource::ResourceIdentity::try_from("origin".to_string()).unwrap(),
            );
            origin.binding = Some(
                crate::resource::RootScope::new()
                    .resolve(crate::resource::RelativeBindingName::new("source")),
            );
            origin.attributes.insert(
                "value".into(),
                Value::Concrete(ConcreteValue::String("CIPHERTEXT_CANARY".into())),
            );
            let bindings = crate::binding_index::ResolvedBindings::pre_apply_live(
                crate::binding_index::LivePreApplyInputs {
                    managed: &[origin],
                    compositions: &[],
                    managed_current: &Default::default(),
                    data_source_values: &crate::data_source_value::DataSourceValues::empty(),
                    remote_bindings: &Default::default(),
                    wait_aliases: &[],
                },
            );
            crate::validation::deferred_types::with_session_for_test(&context, |session| {
                assert_eq!(
                    crate::resolver::resolve_value_for_plan(&value, &bindings, session)
                        .unwrap_err(),
                    error
                );
            });
        }
    });
}

#[test]
fn fixed_decrypt_reason_survives_typed_round_trips_and_discards_untrusted_context() {
    for (failure, message) in FAILURES {
        let error = ResolutionError::Context {
            context: "SDK_MESSAGE_CANARY".into(),
            error: Box::new(ResolutionError::Decrypt(failure)),
        }
        .inside_secret();
        assert_eq!(error, ResolutionError::Decrypt(failure));
        let error = ParseError::from_resolution(error, 7);
        assert_eq!(error.to_string(), message);
        assert_eq!(
            ResolutionError::from(error),
            ResolutionError::Decrypt(failure)
        );
    }
}
