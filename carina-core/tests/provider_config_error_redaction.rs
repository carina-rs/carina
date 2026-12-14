#[path = "support/provider_config_error.rs"]
mod support;

use carina_core::provider::{HostErrorCause, ProviderError, SuspendedValidationId};
use carina_core::provider_text::Retryability;
use carina_core::resource::{ConcreteValue, PublicValue, ResourceId, Value};
use carina_core::test_utils::provider_text::NativeWireFixture;
use indexmap::IndexMap;

const ORIGINAL: &str = "original failure ThrottlingException cause-secret-round2";

#[test]
fn public_configuration_preserves_native_redaction_and_metadata() {
    for retryability in [Retryability::Transient, Retryability::DependencyBlocked] {
        let marker = HostErrorCause::ValidationSuspended(
            SuspendedValidationId::from_keyed_fingerprint([7; 32]),
        );
        let error = ProviderError::timeout_caused_by(
            "public diagnostic",
            std::io::Error::other("[REDACTED]"),
        )
        .with_retryability(retryability)
        .for_resource(ResourceId::with_identity("bucket", "example"))
        .for_provider("mock")
        .with_operation("ValidateConfig")
        .with_status(403)
        .with_code("AccessDenied")
        .with_request_id("request-id")
        .with_host_cause(marker);
        let expected = serde_json::to_value(NativeWireFixture::to_wire(&error)).unwrap();
        let attributes = IndexMap::<String, _>::from([(
            "token".into(),
            carina_core::parser::ProviderConfigValue::public(
                PublicValue::admit(Value::Concrete(ConcreteValue::String("public".into())))
                    .unwrap(),
            ),
        )]);
        let failure =
            carina_core::executor::provider_ready::validate_and_canonicalize_provider_config(
                &support::NativeConfigErrorFactory(error),
                "mock",
                &attributes.into(),
            )
            .unwrap_err();
        let error = failure.provider_error().unwrap();
        let actual = serde_json::to_value(error.to_wire()).unwrap();
        assert!(
            actual == expected,
            "native error metadata or prior redactions changed"
        );
        assert!(
            !actual.to_string().contains(ORIGINAL),
            "native cause redaction was lost"
        );
        assert!(error.retryability() == retryability);
        assert!(error.detail().host_cause() == Some(marker));
    }
}
