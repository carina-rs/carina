use std::fmt;
use std::path::PathBuf;

use carina_core::paths::{CanonicalPath, DisplayPath, PersistedPath};
use carina_core::provider_source::RemoteSourceKey;

use crate::provider_resolver::RegistrySignatureProtection;
use crate::user_trust::UserVerifiedIdentity;

const CARINA_RS_GITHUB_ORG_ID: &str = "260157389";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTrust {
    carina_rs_signed: bool,
}

impl ProviderTrust {
    pub(crate) fn is_carina_rs_signed(&self) -> bool {
        self.carina_rs_signed
    }

    pub(crate) fn from_verified_remote(identity: &UserVerifiedIdentity) -> Option<Self> {
        classify_verified_remote(identity.signer())
    }

    pub(crate) fn untrusted() -> Self {
        Self {
            carina_rs_signed: false,
        }
    }
}

fn classify_verified_remote(
    signature: Option<&RegistrySignatureProtection>,
) -> Option<ProviderTrust> {
    signer_is_carina_rs(signature).then_some(ProviderTrust {
        carina_rs_signed: true,
    })
}

#[derive(Debug, Clone, Eq)]
pub enum ProviderLoadSource {
    LocalFile {
        /// Absolute locator recorded when the provider load is identified.
        path: PersistedPath,
        identity: CanonicalPath,
        source: DisplayPath,
    },
    Remote {
        source: RemoteSourceKey,
    },
}

impl ProviderLoadSource {
    /// Keep the authored label separate from the pinned file identity.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::paths::ResolvedPath;
    /// use carina_provider_resolver::ProviderLoadSource;
    /// let path = ResolvedPath::new(".").unwrap();
    /// let _ = ProviderLoadSource::local_file(&path, path.identity());
    /// ```
    pub fn local_file(path: &carina_core::paths::ResolvedPath, source: DisplayPath) -> Self {
        let identity = path.identity();
        let path = path.persisted_path().clone();
        Self::LocalFile {
            path,
            identity,
            source,
        }
    }
}

impl PartialEq for ProviderLoadSource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::LocalFile { identity, .. },
                Self::LocalFile {
                    identity: other_identity,
                    ..
                },
            ) => identity == other_identity,
            (
                Self::Remote { source },
                Self::Remote {
                    source: other_source,
                },
            ) => source == other_source,
            _ => false,
        }
    }
}

impl fmt::Display for ProviderLoadSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderLoadSource::LocalFile { path, .. } => {
                write!(formatter, "file://{path}")
            }
            ProviderLoadSource::Remote { source } => source.fmt(formatter),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProviderLoadIdentity {
    configured_name: String,
    trust: ProviderTrust,
    source: ProviderLoadSource,
}

impl ProviderLoadIdentity {
    pub fn configured_name(&self) -> &str {
        &self.configured_name
    }

    pub fn trust(&self) -> &ProviderTrust {
        &self.trust
    }

    pub fn source(&self) -> &ProviderLoadSource {
        &self.source
    }

    pub(crate) fn new(
        configured_name: String,
        trust: ProviderTrust,
        source: ProviderLoadSource,
    ) -> Result<Self, ProviderLoadIdentityError> {
        Ok(Self {
            configured_name,
            trust,
            source,
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_test(configured_name: impl Into<String>) -> Self {
        let configured_name = configured_name.into();
        let source = ProviderLoadSource::local_file(
            &carina_core::paths::ResolvedPath::new(format!(
                "/test-providers/{configured_name}.wasm"
            ))
            .unwrap(),
            DisplayPath::new(format!("/test-providers/{configured_name}.wasm")).unwrap(),
        );
        Self {
            configured_name,
            trust: ProviderTrust::untrusted(),
            source,
        }
    }
}

#[derive(Debug)]
pub enum ProviderLoadIdentityError {
    Absolutize {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl fmt::Display for ProviderLoadIdentityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absolutize { path, .. } => write!(
                formatter,
                "failed to make local provider path {} absolute",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ProviderLoadIdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Absolutize { source, .. } => Some(source),
        }
    }
}

fn signer_is_carina_rs(signature: Option<&RegistrySignatureProtection>) -> bool {
    use crate::provider_resolver::SignerPinState;

    matches!(
        signature,
        Some(RegistrySignatureProtection::Required(SignerPinState::Current(pins)))
            if pins.source.repository_owner_id == CARINA_RS_GITHUB_ORG_ID
    )
}

#[cfg(test)]
pub(crate) fn current_signer_for_test(owner_id: &str) -> RegistrySignatureProtection {
    use crate::provider_resolver::{
        CurrentSignerPins, SignerPinState, SourcePin, WorkflowPin, WorkflowPins,
    };
    RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
        source: SourcePin {
            oidc_issuer: "https://token.actions.githubusercontent.com".into(),
            repository_owner_id: owner_id.into(),
            repository_id: "123".into(),
        },
        workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
    }))
}

#[cfg(test)]
mod tests {
    use carina_core::provider_source::{ProviderSource, RemoteSource};

    use super::*;
    use crate::provider_resolver::SignerPinState;

    fn source_key(source: &str) -> RemoteSourceKey {
        match source.parse::<ProviderSource>().unwrap() {
            ProviderSource::Remote(source) => source.source_key(),
            ProviderSource::File(_) => panic!("expected remote source"),
        }
    }

    #[test]
    fn current_carina_rs_signer_is_trusted_for_every_remote_source() {
        for source in [
            "carina-rs/aws",
            "carina-rs/awscc",
            "carina-rs/github",
            "example/widget",
            "registry.example.com/vendor/database",
            "github.com/carina-rs/carina-provider-aws",
            "github.com/example/provider-widget",
        ] {
            let trust =
                classify_verified_remote(Some(&current_signer_for_test(CARINA_RS_GITHUB_ORG_ID)))
                    .unwrap_or_else(|| panic!("Current carina-rs signer must classify {source}"));
            let identity = ProviderLoadIdentity::new(
                "configured-name".into(),
                trust,
                ProviderLoadSource::Remote {
                    source: source_key(source),
                },
            )
            .unwrap();
            assert!(identity.trust().is_carina_rs_signed(), "{source}");
        }
    }

    #[test]
    fn remote_sources_without_current_carina_rs_signer_are_untrusted() {
        for source in [
            "carina-rs/aws",
            "example/widget",
            "github.com/carina-rs/carina-provider-aws",
        ] {
            for signature in [
                None,
                Some(RegistrySignatureProtection::NotRequired),
                Some(RegistrySignatureProtection::Required(
                    SignerPinState::Unpinned,
                )),
                Some(current_signer_for_test("999")),
            ] {
                let trust = classify_verified_remote(signature.as_ref())
                    .unwrap_or_else(ProviderTrust::untrusted);
                let identity = ProviderLoadIdentity::new(
                    "configured-name".into(),
                    trust,
                    ProviderLoadSource::Remote {
                        source: source_key(source),
                    },
                )
                .unwrap();
                assert!(
                    !identity.trust().is_carina_rs_signed(),
                    "{source} with {signature:?} must not auto-consent"
                );
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn local_provider_load_identity_ignores_symlink_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.wasm");
        let link = dir.path().join("link.wasm");
        std::fs::write(&real, b"provider").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let source = |path| {
            ProviderLoadSource::local_file(
                &carina_core::paths::ResolvedPath::new(path).unwrap(),
                DisplayPath::new("real.wasm").unwrap(),
            )
        };
        let real_source = source(real.clone());
        let link_source = source(link.clone());
        assert_ne!(real_source.to_string(), link_source.to_string());
        assert_eq!(real_source, link_source);
        std::fs::remove_file(&link).unwrap();
        assert_eq!(
            real_source, link_source,
            "captured identity must survive alias removal"
        );
        let identity = |source| {
            ProviderLoadIdentity::new("local".into(), ProviderTrust::untrusted(), source).unwrap()
        };
        assert_eq!(identity(real_source), identity(link_source));

        let different = dir.path().join("different.wasm");
        std::fs::write(&different, b"provider").unwrap();
        assert_ne!(source(real), source(different));
    }

    #[test]
    fn untrusted_identity_accepts_any_configured_name_without_gaining_privilege() {
        let identity = ProviderLoadIdentity::new(
            "aws".into(),
            ProviderTrust::untrusted(),
            ProviderLoadSource::local_file(
                &carina_core::paths::ResolvedPath::new("/tmp/aws.wasm").unwrap(),
                DisplayPath::new("aws.wasm").unwrap(),
            ),
        )
        .unwrap();

        assert_eq!(identity.configured_name(), "aws");
        assert!(!identity.trust().is_carina_rs_signed());
    }

    #[test]
    fn normalized_default_registry_host_uses_the_short_source_key() {
        let explicit = source_key("registry.carina-rs.dev/carina-rs/aws");
        let short = source_key("carina-rs/aws");

        assert_eq!(explicit, short);
        assert_eq!(explicit.as_str(), "carina-rs/aws");
        assert!(matches!(
            "carina-rs/aws".parse::<ProviderSource>().unwrap(),
            ProviderSource::Remote(RemoteSource::Registry(_))
        ));
    }
    #[test]
    fn signed_github_source_has_generic_runtime_and_signed_consent() {
        for source in [
            "github.com/carina-rs/carina-provider-github",
            "carina-rs/github",
        ] {
            let trust =
                classify_verified_remote(Some(&current_signer_for_test(CARINA_RS_GITHUB_ORG_ID)))
                    .unwrap();
            let identity = ProviderLoadIdentity::new(
                "configured-name".into(),
                trust,
                ProviderLoadSource::Remote {
                    source: source_key(source),
                },
            )
            .unwrap();
            assert!(identity.trust().is_carina_rs_signed());
        }
    }
}
