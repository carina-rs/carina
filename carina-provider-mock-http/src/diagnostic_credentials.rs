//! Guest-derived secrets registered through the generic diagnostic interface.
use carina_plugin_sdk::core::provider_text::{ProviderDiagnostic, ProviderText};
use carina_plugin_sdk::protected_material::SecretMaterial;
use carina_plugin_sdk::types::{ProviderError, ProviderErrorKind, ReadOutcome, ResourceId};
use carina_plugin_sdk::{EventLevel, ProviderDiagnostics, ProviderEvent};

pub(crate) fn read(id: &ResourceId, mode: &str) -> Result<Option<ReadOutcome>, ProviderError> {
    let register = match mode {
        "__mock_diag_registered__" | "__mock_diag_register_only__" => true,
        "__mock_diag_emit_registered_only__" => false,
        _ => return Ok(None),
    };
    let diagnostics = ProviderDiagnostics::guest();
    if register {
        for secret in [
            "guest-access-canary",
            "guest-key-canary",
            "guest-token-canary",
            "guest-secret-canary",
        ] {
            diagnostics
                .register_secret(SecretMaterial::new(secret.into()))
                .map_err(|error| {
                    ProviderError::from_diagnostic(ProviderErrorKind::Internal, error)
                })?;
        }
    }
    if mode != "__mock_diag_register_only__" {
        let diagnostic = ProviderDiagnostic::message(ProviderText::new(
            "ordinary registered context guest-access-canary guest-key-canary guest-token-canary guest-secret-canary",
        ));
        diagnostics.emit(ProviderEvent::diagnostic(
            EventLevel::Warn,
            "registered".into(),
            &diagnostic,
        ));
    }
    Ok(Some(ReadOutcome::NotFound { id: id.clone() }))
}
