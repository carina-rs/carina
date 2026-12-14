//! Concrete resolver consent retained alongside the loaded factories.
use crate::error::AppError;
use carina_core::{
    EnvironmentSnapshot,
    parser::{ExpandedFile, PreReadProviderSecrets, ProviderContext},
    provider::ProviderInstanceKey,
};
use carina_provider_resolver::{
    ConsentedCredentialNames, VerifiedCredentialDeclaration, VerifiedLoad,
};

/// Runtime consent keyed by the canonical source from the exact verified load.
///
/// ```compile_fail,E0451
/// use carina_cli::wiring::RuntimeCredentialCatalog;
/// let _ = RuntimeCredentialCatalog { sources: Default::default() };
/// ```
#[derive(Debug, Clone)]
pub struct RuntimeCredentialCatalog {
    sources:
        indexmap::IndexMap<carina_provider_resolver::CanonicalSource, ConsentedCredentialNames>,
}
impl RuntimeCredentialCatalog {
    pub(crate) fn from_consented(
        names: impl IntoIterator<Item = ConsentedCredentialNames>,
    ) -> Self {
        Self {
            sources: names
                .into_iter()
                .map(|names| (names.declaration().source().clone(), names))
                .collect(),
        }
    }
}

/// Protected command inputs produced only by the consented pre-read adapter.
///
/// cannot_skip_consented_provider_preread:
/// ```compile_fail,E0451
/// use carina_cli::wiring::PreparedProviderSecrets;
/// use carina_core::parser::PreReadProviderSecrets;
/// let _ = PreparedProviderSecrets { secrets: PreReadProviderSecrets::new([]) };
/// ```
pub struct PreparedProviderSecrets {
    secrets: PreReadProviderSecrets,
}

impl PreparedProviderSecrets {
    pub(crate) fn as_preread(&self) -> &PreReadProviderSecrets {
        &self.secrets
    }
}

pub(super) fn load_consented_credentials(
    project: &carina_core::paths::ResolvedPath,
    load: &VerifiedLoad,
) -> Result<ConsentedCredentialNames, Box<carina_plugin_host::WasmProviderLoadError>> {
    let declaration = VerifiedCredentialDeclaration::read(load)
        .map_err(carina_plugin_host::WasmProviderLoadError::from)?;
    let locked = carina_provider_resolver::load_locked_credentials(project, &declaration)
        .map_err(carina_plugin_host::WasmProviderLoadError::from)?;
    Ok(
        ConsentedCredentialNames::from_lock(locked.as_ref(), declaration, load.carina_rs_signed())
            .map_err(carina_plugin_host::WasmProviderLoadError::from)?,
    )
}

pub(crate) fn pre_read_declared_provider_secrets<E>(
    catalog: &RuntimeCredentialCatalog,
    parsed: &ExpandedFile<E>,
    descriptions: &ProviderContext,
    environment: &EnvironmentSnapshot,
    project: &carina_core::paths::ResolvedPath,
) -> Result<PreparedProviderSecrets, AppError> {
    let mut secrets = Vec::new();
    for provider in &parsed.providers {
        let Some(declaration) = descriptions.provider_config_schemas.get(&provider.name) else {
            continue;
        };
        let defaults = declaration.credential_defaults();
        let omitted: Vec<_> = defaults
            .keys()
            .filter(|attribute| !provider.attributes.contains_key(attribute.as_str()))
            .collect();
        if omitted.is_empty() {
            continue;
        }
        let source = parsed
            .providers
            .iter()
            .find(|root| root.name == provider.name && root.binding.is_none())
            .and_then(|root| root.source.clone())
            .and_then(|source| {
                carina_provider_resolver::CanonicalSource::from_provider_source(source, project)
            });
        let names = source
            .as_ref()
            .and_then(|source| catalog.sources.get(source))
            .filter(|names| {
                names.declaration().attributes() == defaults
                    && names.declaration().provider() == provider.name
            })
            .ok_or_else(|| {
                AppError::Validation(format!(
                    "provider {}: credential consent is missing or stale; run `{}`",
                    provider.name,
                    carina_core::hint::ProjectCommand::new("init", &project.source_label())
                ))
            })?;
        for attribute in omitted {
            if let Some(secret) =
                carina_provider_resolver::read_declared_secret(names, attribute, environment)
                    .map_err(|error| AppError::ProviderSecret(Box::new(error)))?
            {
                secrets.push((
                    (ProviderInstanceKey::from(provider), attribute.clone()),
                    secret,
                ));
            }
        }
    }
    Ok(PreparedProviderSecrets {
        secrets: PreReadProviderSecrets::new(secrets),
    })
}

#[cfg(test)]
pub(crate) fn test_catalog() -> RuntimeCredentialCatalog {
    use carina_provider_resolver::{ProviderLoadIdentity, ProviderTrustClass};
    const JSON: &[u8] = br#"{"version":1,"attributes":{"api_token":{"env":["ACME_TOKEN","ACME_TOKEN_FALLBACK"]},"opt_token":{"env":["OPT_TOKEN"]}}}"#;
    fn leb(output: &mut Vec<u8>, mut n: usize) {
        loop {
            let byte = (n & 127) as u8;
            n >>= 7;
            output.push(byte | if n == 0 { 0 } else { 128 });
            if n == 0 {
                break;
            }
        }
    }
    let mut section = Vec::new();
    leb(&mut section, "carina:credentials".len());
    section.extend_from_slice(b"carina:credentials");
    section.extend_from_slice(JSON);
    let mut bytes = b"\0asm\x0d\0\x01\0".to_vec();
    bytes.push(0);
    leb(&mut bytes, section.len());
    bytes.extend(section);
    let load = VerifiedLoad::for_test(
        bytes,
        ProviderLoadIdentity::for_test("acme", ProviderTrustClass::Untrusted),
    );
    let declaration = VerifiedCredentialDeclaration::read(&load).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let project = carina_core::paths::ResolvedPath::new(directory.path()).unwrap();
    std::fs::write(directory.path().join("carina-providers.lock"), format!("version = 6\n[[provider]]\nname = 'acme'\nmode = 'file'\nsource = {:?}\nsha256 = {:?}\n[provider.credentials]\nconsent = 'explicit'\nattributes = {{ api_token = ['ACME_TOKEN', 'ACME_TOKEN_FALLBACK'], opt_token = ['OPT_TOKEN'] }}\n", declaration.source().to_string(), declaration.sha256().as_str())).unwrap();
    let locked = carina_provider_resolver::load_locked_credentials(&project, &declaration)
        .unwrap()
        .unwrap();
    RuntimeCredentialCatalog::from_consented([ConsentedCredentialNames::from_lock(
        Some(&locked),
        declaration,
        None,
    )
    .unwrap()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use carina_core::schema::{AttributeType, SecretRequirement, ValidatedConfigSchema};
    use std::collections::BTreeMap;
    fn inputs(
        source: &str,
        candidate: &str,
    ) -> (
        ExpandedFile<
            carina_core::parser::ParsedExportParam<
                carina_core::resource::NoPlaceholder,
                carina_core::resource::AbsoluteBindingAddress,
            >,
        >,
        ProviderContext,
    ) {
        let context = ProviderContext::new(EnvironmentSnapshot::new([(
            "ACME_TOKEN".into(),
            "private-catalog-canary".into(),
        )]))
        .with_config_schema(
            "acme",
            ValidatedConfigSchema::builder()
                .secret_attribute(
                    "api_token",
                    AttributeType::string(),
                    SecretRequirement::Required,
                )
                .secret_attribute(
                    "opt_token",
                    AttributeType::string(),
                    SecretRequirement::Optional,
                )
                .build()
                .unwrap(),
        )
        .with_credential_defaults(
            "acme",
            BTreeMap::from([
                (
                    "api_token".into(),
                    vec![candidate.into(), "ACME_TOKEN_FALLBACK".into()],
                ),
                ("opt_token".into(), vec!["OPT_TOKEN".into()]),
            ]),
        )
        .unwrap();
        let parsed = carina_core::parser::parse_file_and_resolve(
            &format!("provider acme {{ source = {source:?} }}"),
            std::path::Path::new("providers.crn"),
            &context,
        )
        .unwrap()
        .into_expanded(&carina_core::schema::SchemaRegistry::new(), &context)
        .unwrap();
        (parsed, context)
    }
    #[test]
    fn runtime_catalog_rejects_same_kind_from_another_source() {
        let (parsed, context) = inputs("file:///test-providers/other.wasm", "ACME_TOKEN");
        assert!(
            pre_read_declared_provider_secrets(
                &test_catalog(),
                &parsed,
                &context,
                &context.environment,
                &carina_core::paths::ResolvedPath::new("/").unwrap()
            )
            .is_err(),
            "a kind name cannot select another source's consent"
        );
    }
    #[test]
    fn runtime_catalog_rejects_a_different_agreed_declaration() {
        let (parsed, context) = inputs("file:///test-providers/acme.wasm", "DIFFERENT_TOKEN");
        assert!(
            pre_read_declared_provider_secrets(
                &test_catalog(),
                &parsed,
                &context,
                &context.environment,
                &carina_core::paths::ResolvedPath::new("/").unwrap()
            )
            .is_err(),
            "the loaded declaration must match the consent witness"
        );
    }
    #[test]
    fn runtime_catalog_accepts_matching_source_and_declaration() {
        let (parsed, context) = inputs("file:///test-providers/acme.wasm", "ACME_TOKEN");
        assert!(
            pre_read_declared_provider_secrets(
                &test_catalog(),
                &parsed,
                &context,
                &context.environment,
                &carina_core::paths::ResolvedPath::new("/").unwrap()
            )
            .is_ok()
        );
    }
}
