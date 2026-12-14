//! Provider resolution: download, cache, and verify provider WASM components.

mod credentials;
mod egress;
pub use credentials::{
    AcceptedCredentialSourceError, AcceptedCredentialSources, ConsentedCredentialNames,
    CredentialConsentError, CredentialLockRecord, CredentialSectionError, LockedCredentials,
    VerifiedCredentialDeclaration, read_declared_secret,
};
#[cfg(test)]
mod credential_tests;
mod github;
mod github_location;
mod http_agent;
mod install_lock;
pub mod provider_resolver;
mod provider_trust;
pub mod revision_resolver;
mod signing;
mod trusted_local;
mod user_trust;
mod verified_artifact;
mod version_resolver;

#[cfg(any(test, feature = "test-utils"))]
pub use verified_artifact::artifact_hash_test_support;

pub use carina_provider_protocol::{HostPattern, HostPatternError};
pub use egress::{
    AcceptedEgressSourceError, AcceptedEgressSources, CanonicalSource, CarinaRsSigned,
    CarryOverRefused, ConsentedEgress, EgressConsent, EgressConsentError, EgressLockRecord,
    EgressSectionError, ExplicitConsent, LockedEgress, Sha256, VerifiedEgressDeclaration,
    is_wasi_http_import,
};
#[cfg(any(test, feature = "test-utils"))]
pub use github::FixtureGithubHttp;
pub use github_location::{ArtifactId, AssetId, CommitSha, ReleaseTag};
pub use install_lock::{GuardedLockFile, ProviderInstallLock};
pub use provider_resolver::*;
pub use provider_trust::{
    ProviderLoadIdentity, ProviderLoadIdentityError, ProviderLoadSource, ProviderTrust,
    ProviderTrustClass, UnverifiedOfficialProviderError, UnverifiedOfficialProviderReason,
};
pub use trusted_local::{GrantParseError, ProviderLoadNotice, TrustedLocalGrants};
pub use user_trust::UserTrustRecord;
pub use verified_artifact::{
    ArtifactSha256, LoadedArtifactIdentity, LoadedArtifactOrigin, LockedArtifactVersion,
    ProviderArtifactBytes, VerifiedArtifact, VerifiedLoad,
};

#[cfg(test)]
pub(crate) fn test_env_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
pub(crate) struct ScopedEnvVar {
    name: &'static str,
    previous: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl ScopedEnvVar {
    #[expect(
        clippy::disallowed_methods,
        reason = "carina_core::github_auth::get_github_token reads GITHUB_TOKEN and PATH from the process; remove once carina#4553 passes an EnvironmentSnapshot"
    )]
    pub(crate) fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(name);
        // SAFETY: callers hold test_env_guard() while this process-wide override is active.
        unsafe { std::env::set_var(name, value) };
        Self { name, previous }
    }
}

#[cfg(test)]
impl Drop for ScopedEnvVar {
    #[expect(
        clippy::disallowed_methods,
        reason = "carina_core::github_auth::get_github_token reads GITHUB_TOKEN and PATH from the process; remove once carina#4553 passes an EnvironmentSnapshot"
    )]
    fn drop(&mut self) {
        // SAFETY: the test still holds test_env_guard() while this guard is dropped.
        match self.previous.take() {
            Some(value) => unsafe { std::env::set_var(self.name, value) },
            None => unsafe { std::env::remove_var(self.name) },
        }
    }
}
