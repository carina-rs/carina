//! Confidential adoption. Only acknowledged registration mints operational wrappers.
use crate::ProviderDiagnostics;
use carina_provider_protocol::diagnostics as wire;
pub use wire::RegistrationError;

#[derive(Debug)]
pub enum RequestPreparationError {
    InvalidHeader(http::header::InvalidHeaderValue),
    InvalidHeaderName(http::header::InvalidHeaderName),
}
impl std::fmt::Display for RequestPreparationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidHeader(_error) => "invalid secret header value",
            Self::InvalidHeaderName(_error) => "invalid secret header name",
        })
    }
}
impl std::error::Error for RequestPreparationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidHeader(error) => Some(error),
            Self::InvalidHeaderName(error) => Some(error),
        }
    }
}

#[cfg(feature = "aws")]
// Native builds without the WASI transport expose source definitions only.
#[cfg_attr(
    not(any(target_arch = "wasm32", test, feature = "test-utils")),
    allow(dead_code, reason = "AWS material is consumed by the WASI transport")
)]
mod aws;
#[cfg(feature = "aws")]
pub use aws::{AwsSessionFuture, AwsSessionMaterial, AwsSessionSource};

/// A service secret awaiting acknowledged diagnostic registration.
pub struct SecretMaterial(String);
impl SecretMaterial {
    pub fn new(secret: String) -> Self {
        Self(secret)
    }
}
/// An acknowledged service secret has no external constructor or plaintext display.
///
/// ```compile_fail,E0451
/// use carina_plugin_sdk::protected_material::RegisteredSecret;
/// let _ = RegisteredSecret { secret: String::new(), diagnostics: todo!() };
/// ```
/// ```compile_fail,E0277
/// use carina_plugin_sdk::protected_material::RegisteredSecret;
/// fn expose(token: RegisteredSecret) { let _ = format!("{token}"); }
/// ```
/// ```
/// use carina_core::provider::ProviderValidationInputs;
/// use carina_plugin_sdk::{ProviderDiagnostics, protected_material::{SecretMaterial, RegisteredRequest}};
/// let inputs = ProviderValidationInputs::for_schema("example");
/// let diagnostics = ProviderDiagnostics::for_validation(&inputs);
/// let token = diagnostics.register_secret(SecretMaterial::new("token".into())).unwrap();
/// assert!(!format!("{token:?}").contains("token"));
/// let _: RegisteredRequest = token.authorize_bearer(http::Request::new(Vec::new())).unwrap();
/// ```
#[derive(Clone)]
pub struct RegisteredSecret {
    secret: String,
    diagnostics: ProviderDiagnostics,
}
macro_rules! opaque_debug {
    ($($ty:ty),*) => { $(impl std::fmt::Debug for $ty {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("<registered protected material>") }
    })* };
}
opaque_debug!(RegisteredSecret);

impl ProviderDiagnostics {
    pub fn register_secret(
        &self,
        material: SecretMaterial,
    ) -> Result<RegisteredSecret, RegistrationError> {
        self.register(wire::ProtectedMaterial::Secret(material.0.clone()))?;
        Ok(RegisteredSecret {
            secret: material.0,
            diagnostics: self.clone(),
        })
    }
}

/// Prepared transport input retaining its runtime diagnostic channel.
///
/// ```compile_fail,E0451
/// use carina_plugin_sdk::protected_material::RegisteredRequest;
/// let _ = RegisteredRequest { request: todo!() };
/// ```
pub struct RegisteredRequest {
    pub(crate) request: http::Request<Vec<u8>>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) diagnostics: ProviderDiagnostics,
}
impl std::fmt::Debug for RegisteredRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredRequest")
            .field("body_bytes", &self.request.body().len())
            .finish()
    }
}
impl ProviderDiagnostics {
    pub(crate) fn prepare_request(&self, request: http::Request<Vec<u8>>) -> RegisteredRequest {
        RegisteredRequest {
            request,
            #[cfg(target_arch = "wasm32")]
            diagnostics: self.clone(),
        }
    }
}
impl RegisteredSecret {
    /// Attach this registered secret as a bearer Authorization header.
    pub fn authorize_bearer(
        &self,
        request: http::Request<Vec<u8>>,
    ) -> Result<RegisteredRequest, RequestPreparationError> {
        let value = http::HeaderValue::from_str(&format!("Bearer {}", self.secret))
            .map_err(RequestPreparationError::InvalidHeader)?;
        Ok(self.with_header(request, http::header::AUTHORIZATION, value))
    }

    /// Attach the raw secret as a named header, for example `x-api-key`.
    /// Invalid names and values return value-free errors before transport.
    pub fn authorize_header(
        &self,
        request: http::Request<Vec<u8>>,
        name: &str,
    ) -> Result<RegisteredRequest, RequestPreparationError> {
        let name = http::HeaderName::from_bytes(name.as_bytes())
            .map_err(RequestPreparationError::InvalidHeaderName)?;
        let value = http::HeaderValue::from_str(&self.secret)
            .map_err(RequestPreparationError::InvalidHeader)?;
        Ok(self.with_header(request, name, value))
    }

    fn with_header(
        &self,
        mut request: http::Request<Vec<u8>>,
        name: http::HeaderName,
        mut value: http::HeaderValue,
    ) -> RegisteredRequest {
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
        self.diagnostics.prepare_request(request)
    }
}
