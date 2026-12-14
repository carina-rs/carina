//! Agreement between exact component metadata and its validated config schema.
use carina_core::{
    provider_text::DiagnosticText,
    schema::{ConfigSecrecy, ValidatedConfigSchema},
};
use carina_provider_resolver::VerifiedCredentialDeclaration;
use std::{collections::BTreeMap, fmt};

/// Descriptive defaults whose attributes were checked against the loaded schema.
///
/// cannot_forge_agreed_credentials:
/// ```compile_fail,E0451
/// use carina_plugin_host::AgreedCredentialDeclaration;
/// let _ = AgreedCredentialDeclaration { declaration: panic!() };
/// ```
///
/// ```
/// use carina_plugin_host::{AgreedCredentialDeclaration, CredentialAgreementError};
/// use carina_provider_resolver::{VerifiedCredentialDeclaration, VerifiedLoad};
/// use carina_core::schema::ValidatedConfigSchema;
/// fn agree(load: &VerifiedLoad, schema: ValidatedConfigSchema) {
///     let declaration = VerifiedCredentialDeclaration::read(load).unwrap();
///     let _ = AgreedCredentialDeclaration::check(declaration, schema);
/// }
/// ```
#[derive(Debug, Clone)]
pub struct AgreedCredentialDeclaration {
    declaration: VerifiedCredentialDeclaration,
}
impl AgreedCredentialDeclaration {
    pub fn check(
        declaration: VerifiedCredentialDeclaration,
        schema: ValidatedConfigSchema,
    ) -> Result<Self, CredentialAgreementError> {
        for attribute in declaration.attributes().keys() {
            let Some(config) = schema.parts().get(attribute) else {
                return Err(CredentialAgreementError::UnknownAttribute {
                    provider: declaration.provider().into(),
                    attribute: attribute.clone(),
                });
            };
            if !matches!(config.secrecy(), ConfigSecrecy::Secret(_)) {
                return Err(CredentialAgreementError::PublicAttribute {
                    provider: declaration.provider().into(),
                    attribute: attribute.clone(),
                });
            }
        }
        Ok(Self { declaration })
    }
    pub fn attributes(&self) -> &BTreeMap<String, Vec<String>> {
        self.declaration.attributes()
    }
}

#[derive(Debug)]
pub enum CredentialAgreementError {
    UnknownAttribute { provider: String, attribute: String },
    PublicAttribute { provider: String, attribute: String },
}
impl fmt::Display for CredentialAgreementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAttribute {
                provider,
                attribute,
            } => write!(
                f,
                "provider {} declares a default environment variable for {}, which is not in its configuration schema",
                DiagnosticText::new(provider),
                DiagnosticText::new(attribute)
            ),
            Self::PublicAttribute {
                provider,
                attribute,
            } => write!(
                f,
                "provider {} declares a default environment variable for {}, which is not a secret configuration attribute",
                DiagnosticText::new(provider),
                DiagnosticText::new(attribute)
            ),
        }
    }
}
impl std::error::Error for CredentialAgreementError {}
