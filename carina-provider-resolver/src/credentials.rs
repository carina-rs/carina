//! Source-bound declaration and consent evidence. Only this module reads defaults.
use crate::{CanonicalSource, CarinaRsSigned, Sha256, VerifiedLoad};
use carina_core::{
    EnvironmentSnapshot,
    paths::ResolvedPath,
    resource::{ProviderEnvSecret, SecretPayload},
    validation::provider_secrets::ProviderSecretResolutionError,
};
use carina_provider_protocol::credentials::{
    CREDENTIALS_SECTION_NAME, CREDENTIALS_SECTION_VERSION, CredentialDeclaration,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fmt, io,
};
use wasmparser::{Parser, Payload};

/// Exact metadata read from retained, resolver-verified component bytes.
///
/// cannot_forge_verified_credentials:
/// ```compile_fail,E0451
/// use carina_provider_resolver::VerifiedCredentialDeclaration;
/// let _ = VerifiedCredentialDeclaration { source: panic!(), sha256: panic!(), provider: "acme".into(), attributes: Default::default() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCredentialDeclaration {
    source: CanonicalSource,
    sha256: Sha256,
    provider: String,
    attributes: BTreeMap<String, Vec<String>>,
}
impl VerifiedCredentialDeclaration {
    pub fn read(load: &VerifiedLoad) -> Result<Self, CredentialSectionError> {
        let mut section = None;
        for payload in Parser::new(0).parse_all(load.bytes().as_bytes()) {
            if let Payload::CustomSection(custom) = payload.map_err(CredentialSectionError::Wasm)?
                && custom.name() == CREDENTIALS_SECTION_NAME
            {
                if section.is_some() {
                    return Err(CredentialSectionError::Duplicate);
                }
                section = Some(custom.data());
            }
        }
        let attributes = if let Some(section) = section {
            let raw: CredentialDeclaration =
                serde_json::from_slice(section).map_err(CredentialSectionError::Json)?;
            if raw.version != CREDENTIALS_SECTION_VERSION {
                return Err(CredentialSectionError::Version(raw.version));
            }
            let attributes = raw
                .attributes
                .into_iter()
                .map(|(name, attribute)| (name, attribute.env))
                .collect();
            validate_names(&attributes)?;
            attributes
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            source: CanonicalSource::from_load(load),
            sha256: Sha256::from_lock(load.artifact().sha256().into()),
            provider: load.identity().configured_name().into(),
            attributes,
        })
    }
    pub fn source(&self) -> &CanonicalSource {
        &self.source
    }
    pub fn sha256(&self) -> &Sha256 {
        &self.sha256
    }
    pub fn provider(&self) -> &str {
        &self.provider
    }
    pub fn attributes(&self) -> &BTreeMap<String, Vec<String>> {
        &self.attributes
    }
}

fn validate_names(
    attributes: &BTreeMap<String, Vec<String>>,
) -> Result<(), CredentialSectionError> {
    for names in attributes.values() {
        if names.is_empty() {
            return Err(CredentialSectionError::Names);
        }
        let mut seen = HashSet::new();
        for name in names {
            if name.is_empty() || name.contains(['=', '\0']) || !seen.insert(name) {
                return Err(CredentialSectionError::Names);
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
pub enum CredentialSectionError {
    Duplicate,
    Version(u32),
    Json(serde_json::Error),
    Wasm(wasmparser::BinaryReaderError),
    Names,
}
impl fmt::Display for CredentialSectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => f.write_str("provider contains duplicate carina:credentials sections"),
            Self::Version(version) => write!(f, "unknown credential declaration version {version}"),
            Self::Json(error) => write!(f, "malformed credential declaration JSON: {error}"),
            Self::Wasm(error) => write!(f, "failed to read provider component: {error}"),
            Self::Names => f.write_str("invalid credential environment variable names: lists must be nonempty and contain distinct, nonempty names without '=' or NUL"),
        }
    }
}
impl std::error::Error for CredentialSectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Wasm(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ConsentKind {
    Explicit,
    CarinaRsSigned,
}

/// Name-only lock evidence, minted by checked decoding or consent recording.
///
/// ```compile_fail,E0451
/// use carina_provider_resolver::CredentialLockRecord;
/// let _ = CredentialLockRecord { consent: panic!(), attributes: Default::default() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CredentialLockRecord {
    consent: ConsentKind,
    attributes: BTreeMap<String, Vec<String>>,
}
impl<'de> Deserialize<'de> for CredentialLockRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            consent: ConsentKind,
            attributes: BTreeMap<String, Vec<String>>,
        }
        let raw = Raw::deserialize(deserializer)?;
        validate_names(&raw.attributes).map_err(serde::de::Error::custom)?;
        Ok(Self {
            consent: raw.consent,
            attributes: raw.attributes,
        })
    }
}
impl CredentialLockRecord {
    pub fn attributes(&self) -> &BTreeMap<String, Vec<String>> {
        &self.attributes
    }
    pub(crate) fn record_signed(
        declaration: &VerifiedCredentialDeclaration,
        signed: &CarinaRsSigned,
    ) -> Result<Self, CredentialConsentError> {
        if !signed.matches(declaration.source(), declaration.sha256()) {
            return Err(CredentialConsentError::MissingSignedWitness);
        }
        Ok(Self {
            consent: ConsentKind::CarinaRsSigned,
            attributes: declaration.attributes.clone(),
        })
    }
}

/// A record selected by canonical source and artifact lookup.
///
/// ```compile_fail,E0451
/// use carina_provider_resolver::LockedCredentials;
/// let _ = LockedCredentials { source: panic!(), sha256: panic!(), record: panic!() };
/// ```
#[derive(Debug, Clone)]
pub struct LockedCredentials {
    source: CanonicalSource,
    sha256: Sha256,
    record: CredentialLockRecord,
}
impl LockedCredentials {
    pub(crate) fn for_artifact(
        lock: &crate::LockFile,
        declaration: &VerifiedCredentialDeclaration,
        project: &ResolvedPath,
    ) -> Option<Self> {
        let (entry, record) = lock.credential_record_for_artifact(declaration, project)?;
        let source = CanonicalSource::from_provider_source(entry.kind.source(), project)?;
        if source != declaration.source
            || (!source.is_file() && entry.sha256 != declaration.sha256.as_str())
        {
            return None;
        }
        Some(Self {
            source,
            sha256: Sha256::from_lock(entry.sha256.clone()),
            record: record.clone(),
        })
    }
}

/// Explicit acceptance selectors for credentials, independent of egress.
///
/// ```compile_fail,E0423
/// use carina_provider_resolver::AcceptedCredentialSources;
/// let _ = AcceptedCredentialSources(Default::default());
/// ```
#[derive(Debug, Clone)]
pub struct AcceptedCredentialSources(HashSet<CanonicalSource>);
impl AcceptedCredentialSources {
    pub fn parse_os(
        cli: &[String],
        environment: Option<&OsStr>,
        project: &ResolvedPath,
    ) -> Result<Self, AcceptedCredentialSourceError> {
        let mut sources = HashSet::new();
        for value in cli {
            sources.insert(
                crate::egress::normalize_accepted_source(value, project)
                    .map_err(AcceptedCredentialSourceError)?,
            );
        }
        if let Some(environment) = environment.filter(|value| !value.is_empty()) {
            let value = environment.to_str().ok_or_else(|| {
                AcceptedCredentialSourceError(
                    crate::AcceptedEgressSourceError::NonUtf8Environment {
                        value: environment.to_owned(),
                    },
                )
            })?;
            for value in value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                sources.insert(
                    crate::egress::normalize_accepted_source(value, project)
                        .map_err(AcceptedCredentialSourceError)?,
                );
            }
        }
        Ok(Self(sources))
    }
    pub(crate) fn accepts(
        &self,
        declaration: &VerifiedCredentialDeclaration,
    ) -> Option<ConsentGiven> {
        self.0.contains(declaration.source()).then(|| ConsentGiven {
            declaration: declaration.clone(),
            kind: ConsentGivenKind::AcceptedSource,
        })
    }
}
#[derive(Debug)]
pub struct AcceptedCredentialSourceError(crate::AcceptedEgressSourceError);
impl fmt::Display for AcceptedCredentialSourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .fmt_for(f, "--accept-credentials", "CARINA_ACCEPT_CREDENTIALS")
    }
}
impl std::error::Error for AcceptedCredentialSourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ConsentGiven {
    declaration: VerifiedCredentialDeclaration,
    kind: ConsentGivenKind,
}
#[derive(Debug, Clone, Copy)]
enum ConsentGivenKind {
    Prompt,
    AcceptedSource,
}
pub(crate) fn prompt_for_consent(
    declaration: &VerifiedCredentialDeclaration,
    input: &mut impl io::BufRead,
    output: &mut impl io::Write,
) -> io::Result<Option<ConsentGiven>> {
    write!(output, "Allow? [y/N] ")?;
    output.flush()?;
    let mut response = String::new();
    input.read_line(&mut response)?;
    Ok(
        matches!(response.trim().to_ascii_lowercase().as_str(), "y" | "yes").then(|| {
            ConsentGiven {
                declaration: declaration.clone(),
                kind: ConsentGivenKind::Prompt,
            }
        }),
    )
}

/// Concrete source/declaration consent; never a flag or a list of strings.
///
/// cannot_forge_consented_names:
/// ```compile_fail,E0451
/// use carina_provider_resolver::ConsentedCredentialNames;
/// let _ = ConsentedCredentialNames { declaration: panic!(), consent: panic!() };
/// ```
/// cannot_mint_consent_from_flag:
/// ```compile_fail,E0308
/// use carina_provider_resolver::ConsentedCredentialNames;
/// let _ = ConsentedCredentialNames::from_lock(None, panic!(), Some(true));
/// ```
///
/// The positive path derives each witness from the same verified artifact and
/// its checked lock lookup:
/// ```
/// use carina_provider_resolver::{
///     AcceptedCredentialSources, ConsentedCredentialNames, VerifiedCredentialDeclaration,
///     VerifiedLoad, load_locked_credentials, read_declared_secret,
/// };
/// use carina_core::{EnvironmentSnapshot, paths::ResolvedPath};
/// fn resolve(project: &ResolvedPath, load: &VerifiedLoad, environment: &EnvironmentSnapshot)
///     -> Result<(), Box<dyn std::error::Error>>
/// {
///     let _selectors = AcceptedCredentialSources::parse_os(&[], None, project)?;
///     let declaration = VerifiedCredentialDeclaration::read(load)?;
///     let locked = load_locked_credentials(project, &declaration)?;
///     let consented = ConsentedCredentialNames::from_lock(
///         locked.as_ref(), declaration, load.carina_rs_signed(),
///     )?;
///     let _protected = read_declared_secret(&consented, "api_token", environment)?;
///     Ok(())
/// }
/// ```
#[derive(Debug, Clone)]
pub struct ConsentedCredentialNames {
    declaration: VerifiedCredentialDeclaration,
    consent: ConsentKind,
}
impl ConsentedCredentialNames {
    pub fn from_lock(
        entry: Option<&LockedCredentials>,
        declaration: VerifiedCredentialDeclaration,
        signed: Option<CarinaRsSigned>,
    ) -> Result<Self, CredentialConsentError> {
        let Some(entry) = entry else {
            if !declaration.attributes.is_empty() {
                return Err(CredentialConsentError::DeclarationMismatch);
            }
            return Ok(Self {
                declaration,
                consent: ConsentKind::Explicit,
            });
        };
        if entry.source != declaration.source
            || entry.record.attributes != declaration.attributes
            || (!entry.source.is_file() && entry.sha256 != declaration.sha256)
        {
            return Err(CredentialConsentError::DeclarationMismatch);
        }
        if entry.record.consent == ConsentKind::CarinaRsSigned
            && !signed
                .as_ref()
                .is_some_and(|signed| signed.matches(&declaration.source, &declaration.sha256))
        {
            return Err(CredentialConsentError::MissingSignedWitness);
        }
        Ok(Self {
            declaration,
            consent: entry.record.consent,
        })
    }
    pub(crate) fn granted(
        declaration: VerifiedCredentialDeclaration,
        given: ConsentGiven,
    ) -> Result<Self, CredentialConsentError> {
        let ConsentGiven {
            declaration: approved,
            kind,
        } = given;
        if approved.source != declaration.source || approved.attributes != declaration.attributes {
            return Err(CredentialConsentError::GrantMismatch);
        }
        match kind {
            ConsentGivenKind::Prompt | ConsentGivenKind::AcceptedSource => Ok(Self {
                declaration,
                consent: ConsentKind::Explicit,
            }),
        }
    }
    pub fn declaration(&self) -> &VerifiedCredentialDeclaration {
        &self.declaration
    }
    pub(crate) fn lock_record(&self) -> CredentialLockRecord {
        CredentialLockRecord {
            consent: self.consent,
            attributes: self.declaration.attributes.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialConsentError {
    DeclarationMismatch,
    MissingSignedWitness,
    GrantMismatch,
}
impl fmt::Display for CredentialConsentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self { Self::DeclarationMismatch => "the provider's credential declaration differs from the lock", Self::MissingSignedWitness => "the lock claims carina-rs-signed credential consent, but this load has no carina-rs signature witness", Self::GrantMismatch => "credential consent does not match this provider source and declaration" })
    }
}
impl std::error::Error for CredentialConsentError {}

/// The sole reader of provider-declared defaults. Plaintext is sealed here.
///
/// declared_reader_requires_concrete_consented_names:
/// ```compile_fail,E0308
/// use carina_provider_resolver::read_declared_secret;
/// use carina_core::EnvironmentSnapshot;
/// let _ = read_declared_secret(&vec!["TOKEN"], "api_token", &EnvironmentSnapshot::new([]));
/// ```
pub fn read_declared_secret(
    names: &ConsentedCredentialNames,
    attribute: &str,
    environment: &EnvironmentSnapshot,
) -> Result<Option<ProviderEnvSecret>, ProviderSecretResolutionError> {
    for variable in names
        .declaration
        .attributes
        .get(attribute)
        .into_iter()
        .flatten()
    {
        if let Some(value) = environment
            .get(variable)
            .and_then(OsStr::to_str)
            .filter(|value| !value.is_empty())
        {
            return Ok(Some(SecretPayload::from_provider_env(
                variable.clone(),
                value.to_owned(),
            )));
        }
    }
    Ok(None)
}
