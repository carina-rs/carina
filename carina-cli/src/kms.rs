//! AWS KMS decryptor for the DSL `decrypt(...)` built-in.
//!
//! The parser's `ProviderContext.decryptor` is an `Option<DecryptorFn>`
//! returning only the closed, source-free [`DecryptError`] on failure.
//! `create_provider_context` in `carina-cli`'s `main` builds and
//! installs the production decryptor; this module owns the per-call
//! logic (base64 decode → `KMS:Decrypt` → response unwrap → UTF-8
//! decode) so a test can drive it with a mock `aws_sdk_kms::Client`
//! (see `carina-cli/tests/kms_decryptor_winterbaume.rs`, #3227).
//!
//! Two entry points share [`decrypt_one`]:
//!
//! - [`build_kms_decryptor`] (test seam): takes an already-built KMS
//!   client and returns a [`DecryptorFn`] that wraps it. Used by the
//!   integration test against `winterbaume`.
//! - `create_provider_context` in `main.rs` (production): keeps the
//!   `static OnceCell<aws_sdk_kms::Client>` it has always had so the
//!   real binary still loads SDK config lazily on the first
//!   `decrypt()` call. Its closure resolves the cell and then calls
//!   [`decrypt_one`] with the result.

use aws_credential_types::provider::error::CredentialsError;
use aws_sdk_kms::Client;
use aws_sdk_kms::error::SdkError;
use aws_sdk_kms::operation::decrypt::DecryptError as KmsDecryptError;
use aws_sdk_kms::primitives::Blob;
use base64::Engine;
use carina_core::parser::{DecryptError, DecryptorFn};
use std::error::Error;

/// Discard SDK data at the adapter boundary. Only typed causes and service
/// codes participate; even an unknown error's message must never be formatted.
fn classify_kms_error<R: std::fmt::Debug + 'static>(
    error: &SdkError<KmsDecryptError, R>,
) -> DecryptError {
    let mut cause: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if current.is::<CredentialsError>() {
            return DecryptError::CredentialsUnavailable;
        }
        cause = current.source();
    }
    match error {
        SdkError::ServiceError(context) => classify_kms_service_error(context.err()),
        SdkError::ConstructionFailure(_)
        | SdkError::TimeoutError(_)
        | SdkError::DispatchFailure(_)
        | SdkError::ResponseError(_) => DecryptError::Other,
        // The SDK envelope is external and nonexhaustive.
        _ => DecryptError::Other,
    }
}

fn classify_kms_service_error(error: &KmsDecryptError) -> DecryptError {
    match error {
        KmsDecryptError::NotFoundException(_) | KmsDecryptError::DisabledException(_) => {
            DecryptError::KeyNotFoundOrDisabled
        }
        KmsDecryptError::IncorrectKeyException(_)
        | KmsDecryptError::InvalidCiphertextException(_)
        | KmsDecryptError::InvalidGrantTokenException(_)
        | KmsDecryptError::InvalidKeyUsageException(_)
        | KmsDecryptError::KeyUnavailableException(_)
        | KmsDecryptError::KmsInvalidStateException(_)
        | KmsDecryptError::KmsInternalException(_)
        | KmsDecryptError::DependencyTimeoutException(_)
        | KmsDecryptError::DryRunOperationException(_) => DecryptError::Other,
        // Authentication and access failures are unmodeled for this operation.
        // Future SDK service variants are also classified by metadata code.
        _ => match error.meta().code() {
            Some(
                "UnrecognizedClientException"
                | "InvalidClientTokenId"
                | "ExpiredToken"
                | "ExpiredTokenException",
            ) => DecryptError::CredentialsUnavailable,
            Some("AccessDeniedException" | "AccessDenied") => DecryptError::AccessDenied,
            _ => DecryptError::Other,
        },
    }
}

/// Decrypt a single base64-encoded ciphertext using the given client.
///
/// Failures retain only a fixed reason; decoder and SDK causes are discarded.
// Note: `pub` (not `pub(crate)`) because `carina-cli` exposes both a
// library (`lib.rs`) and a binary (`main.rs`), which cargo treats as
// distinct crates — the binary's `main.rs` imports this as an external
// crate (`carina_cli::kms::decrypt_one`), so `pub(crate)` would hide it.
pub async fn decrypt_one(
    client: &Client,
    ciphertext: &str,
    key: Option<&str>,
) -> Result<String, DecryptError> {
    let blob = base64::engine::general_purpose::STANDARD
        .decode(ciphertext)
        .map_err(|_| DecryptError::InvalidBase64)?;

    let mut req = client.decrypt().ciphertext_blob(Blob::new(blob));
    if let Some(k) = key {
        req = req.key_id(k);
    }

    let resp = req
        .send()
        .await
        .map_err(|error| classify_kms_error(&error))?;

    let plaintext = resp.plaintext().ok_or(DecryptError::Other)?;

    String::from_utf8(plaintext.as_ref().to_vec()).map_err(|_| DecryptError::InvalidUtf8)
}

/// Build a [`DecryptorFn`] backed by the given KMS client.
///
/// The returned closure uses `tokio::task::block_in_place` +
/// `Handle::current().block_on(...)` so it can be invoked
/// synchronously from inside parser evaluation.
///
/// # Panics
///
/// The returned closure panics if invoked outside a multi-threaded
/// tokio runtime: `tokio::task::block_in_place` panics on the
/// `current_thread` runtime and `Handle::current()` panics off any
/// runtime. Production calls go through `#[tokio::main]` (multi-thread
/// by default); tests must use `#[tokio::test(flavor = "multi_thread")]`.
pub fn build_kms_decryptor(client: Client) -> DecryptorFn {
    std::sync::Arc::new(move |ciphertext, key| {
        let ciphertext = ciphertext.to_string();
        let key = key.map(|k| k.to_string());
        let client = client.clone();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(async move { decrypt_one(&client, &ciphertext, key.as_deref()).await })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_kms::error::{ConnectorError, ErrorMetadata};

    const SDK_MESSAGE: &str = "SDK_MESSAGE_CANARY AccessDeniedException ExpiredToken NotFoundException disabled credentials";

    fn assert_classified(error: DecryptError, expected: DecryptError) {
        assert_eq!(error, expected);
        assert!(error.source().is_none());
        assert!(!format!("{error:?} {error}").contains("CANARY"));
    }

    #[test]
    fn every_modeled_decrypt_error_is_classified_by_kind() {
        macro_rules! modeled {
            ($variant:ident) => {
                KmsDecryptError::$variant(
                    aws_sdk_kms::types::error::$variant::builder()
                        .message(SDK_MESSAGE)
                        .build(),
                )
            };
        }
        for error in [modeled!(NotFoundException), modeled!(DisabledException)] {
            assert_classified(
                classify_kms_service_error(&error),
                DecryptError::KeyNotFoundOrDisabled,
            );
        }
        for error in [
            modeled!(IncorrectKeyException),
            modeled!(InvalidCiphertextException),
            modeled!(InvalidGrantTokenException),
            modeled!(InvalidKeyUsageException),
            modeled!(KeyUnavailableException),
            modeled!(KmsInvalidStateException),
            modeled!(KmsInternalException),
            modeled!(DependencyTimeoutException),
            modeled!(DryRunOperationException),
        ] {
            assert_classified(classify_kms_service_error(&error), DecryptError::Other);
        }
    }

    #[test]
    fn unmodeled_service_errors_use_only_metadata_codes() {
        for (code, expected) in [
            (
                Some("UnrecognizedClientException"),
                DecryptError::CredentialsUnavailable,
            ),
            (
                Some("InvalidClientTokenId"),
                DecryptError::CredentialsUnavailable,
            ),
            (Some("ExpiredToken"), DecryptError::CredentialsUnavailable),
            (
                Some("ExpiredTokenException"),
                DecryptError::CredentialsUnavailable,
            ),
            (Some("AccessDeniedException"), DecryptError::AccessDenied),
            (Some("AccessDenied"), DecryptError::AccessDenied),
            (Some("UnknownCode_CANARY"), DecryptError::Other),
            (Some("NotFoundException"), DecryptError::Other),
            (Some("DisabledException"), DecryptError::Other),
            (Some("accessdeniedexception"), DecryptError::Other),
            (None, DecryptError::Other),
        ] {
            let mut metadata = ErrorMetadata::builder().message(SDK_MESSAGE);
            if let Some(code) = code {
                metadata = metadata.code(code);
            }
            let error = KmsDecryptError::generic(metadata.build());
            assert_classified(classify_kms_service_error(&error), expected);
            assert_classified(
                classify_kms_error(&SdkError::service_error(error, ())),
                expected,
            );
        }
    }

    fn credential_errors() -> [CredentialsError; 6] {
        [
            CredentialsError::not_loaded(SDK_MESSAGE),
            CredentialsError::not_loaded_no_source(),
            CredentialsError::invalid_configuration(SDK_MESSAGE),
            CredentialsError::provider_error(SDK_MESSAGE),
            CredentialsError::provider_timed_out(std::time::Duration::from_secs(1)),
            CredentialsError::unhandled(SDK_MESSAGE),
        ]
    }

    #[derive(Debug)]
    struct CredentialContext(CredentialsError);

    impl std::fmt::Display for CredentialContext {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("CREDENTIAL_CONTEXT_CANARY")
        }
    }

    impl std::error::Error for CredentialContext {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn typed_credentials_are_found_through_construction_and_dispatch_sources() {
        for error in credential_errors() {
            let error =
                SdkError::<KmsDecryptError, ()>::construction_failure(CredentialContext(error));
            assert_classified(
                classify_kms_error(&error),
                DecryptError::CredentialsUnavailable,
            );
        }
        for error in credential_errors() {
            let error = SdkError::<KmsDecryptError, ()>::dispatch_failure(ConnectorError::other(
                Box::new(CredentialContext(error)),
                None,
            ));
            assert_classified(
                classify_kms_error(&error),
                DecryptError::CredentialsUnavailable,
            );
        }
    }

    #[test]
    fn noncredential_sdk_envelopes_ignore_misleading_cause_text() {
        for error in [
            SdkError::<KmsDecryptError, ()>::construction_failure(SDK_MESSAGE),
            SdkError::timeout_error(SDK_MESSAGE),
            SdkError::dispatch_failure(ConnectorError::io(SDK_MESSAGE.into())),
            SdkError::response_error(SDK_MESSAGE, ()),
        ] {
            assert_classified(classify_kms_error(&error), DecryptError::Other);
        }
    }

    struct Unformattable;
    impl std::fmt::Debug for Unformattable {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            panic!("SDK Debug must never be invoked")
        }
    }
    impl std::fmt::Display for Unformattable {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            panic!("SDK Display must never be invoked")
        }
    }
    impl Error for Unformattable {}

    #[test]
    fn classification_never_formats_unknown_sdk_causes() {
        let service = KmsDecryptError::unhandled(Unformattable);
        assert_classified(classify_kms_service_error(&service), DecryptError::Other);
        assert_classified(
            classify_kms_error(&SdkError::service_error(service, ())),
            DecryptError::Other,
        );
        let error = SdkError::<KmsDecryptError, ()>::construction_failure(Unformattable);
        assert_classified(classify_kms_error(&error), DecryptError::Other);
        let error = SdkError::<KmsDecryptError, ()>::construction_failure(
            CredentialsError::provider_error(Unformattable),
        );
        assert_classified(
            classify_kms_error(&error),
            DecryptError::CredentialsUnavailable,
        );
    }
}
