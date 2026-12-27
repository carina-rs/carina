//! Provider resolution: download, cache, and verify provider WASM components.

use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use semver::Version;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use carina_core::UserDirs;
use carina_core::hint::ProjectCommand;
use carina_core::parser::ProviderLoadingConfig;
use carina_core::paths::{DisplayPath, PersistedPath, ResolvedPath};
use carina_core::provider_source::{
    FileSource, GithubSource, ProviderSource, RegistrySource, RemoteSource, RemoteSourceKey,
};
use carina_core::version_constraint::VersionConstraint;

#[cfg(any(test, feature = "test-utils"))]
use crate::github::FixtureGithubHttp;
use crate::github::{EnvironmentGithubTokenProvider, GithubApi, GithubHttp, UreqGithubHttp};
use crate::github_location::{ArtifactId, AssetId, CommitSha, ReleaseTag, RepoSlug};
use crate::http_agent::{ProviderAgent, provider_agent, transport_error, url_host};
use crate::install_lock::{
    GlobalArtifactPath, GuardedLockFile, ProviderInstallLock, StagedArtifact,
    global_cache_artifact_path, install_global_artifact_atomically,
    install_project_artifact_atomically, install_project_artifact_from_global_cache,
};
use crate::provider_trust::{ProviderLoadIdentity, ProviderLoadSource, ProviderTrust};
use crate::signing;
#[cfg(test)]
use crate::user_trust::user_trust_record_exists;
use crate::user_trust::{CacheReusePermit, UserTrustRecordError, load_user_verified_identity};
use crate::verified_artifact::{
    DownloadedArtifact, GithubReleaseArtifactPin, LoadedArtifactIdentity, LockArtifactSelection,
    ProviderArtifactBytes, PublishedVersionIntent, VerifiedArtifact, VerifiedArtifactError,
    VerifiedLoad, lock_artifact_selection, lookup_github_release_artifact_pin, publish_download,
    record_verified_registry_origin_download,
};
#[cfg(test)]
use crate::verified_artifact::{LoadedArtifactOrigin, record_test_github_origin_download};
use crate::version_resolver::{
    GithubRelease, ReleaseAssetVerificationError, VerifiedReleaseAsset,
    fetch_latest_release_with_api, fetch_releases_with_api, resolve_from_releases,
    verify_fresh_release_asset,
};

pub(crate) const PROVIDER_LOCK_FILE_NAME: &str = "carina-providers.lock";

/// Return the provider lock-file path for a project directory.
pub fn provider_lock_path(project_dir: &Path) -> PathBuf {
    project_dir.join(PROVIDER_LOCK_FILE_NAME)
}

// Share one schema between serialization and the private entry decoder without
// exposing a second Deserialize implementation for the in-memory pin.
macro_rules! define_lock_entry_kind {
    ($(#[$attribute:meta])* pub enum LockEntryKind { $($variants:tt)* }) => {
        #[derive(Debug, Clone, Serialize, PartialEq, Eq)]
        $(#[$attribute])*
        pub enum LockEntryKind { $($variants)* }

        #[derive(Deserialize)]
        $(#[$attribute])*
        #[serde(remote = "LockEntryKind")]
        enum CurrentProviderPin { $($variants)* }
    };
}

define_lock_entry_kind! {
    /// Distinguishes the shapes a lock entry can take. Encoded as a tagged
    /// enum so that invalid field combinations (e.g. `version = ""` *and*
    /// `revision = "main"`, the root cause of #2028) can't be constructed at
    /// all — no runtime validator, no empty-string filler.
    ///
    /// Serialized with an explicit `mode` discriminator so the on-disk shape is
    /// unambiguous:
    ///
    /// ```toml
    /// [[provider]]
    /// name = "aws"; source = "..."; sha256 = "..."
    /// mode = "version"
    /// version = "0.5.2"
    /// constraint = "~0.5.0"
    /// ```
    #[serde(tag = "mode", rename_all = "lowercase")]
    pub enum LockEntryKind {
        /// Registry provider pinned to a published version.
        Version {
            #[serde(skip_serializing, deserialize_with = "decode_registry_source")]
            source: RegistrySource,
            version: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            constraint: Option<String>,
        },
        /// GitHub release pinned to both its semver cache key and exact tag.
        #[serde(rename = "release")]
        GithubRelease {
            #[serde(skip_serializing, deserialize_with = "decode_github_source")]
            source: GithubSource,
            version: Version,
            tag: ReleaseTag,
            asset_id: AssetId,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            constraint: Option<String>,
        },
        /// Provider built from a git revision (branch/tag/SHA) via CI artifacts.
        Revision {
            #[serde(skip_serializing, deserialize_with = "decode_github_source")]
            source: GithubSource,
            revision: String,
            resolved_sha: CommitSha,
            artifact_id: ArtifactId,
        },
        /// Registry-hosted provider resolved by following a branch revision.
        RegistryRevision {
            #[serde(skip_serializing, deserialize_with = "decode_registry_source")]
            source: RegistrySource,
            revision: String,
            version: String,
        },
        /// Local `file://` provider — identified entirely by `source`.
        File {
            #[serde(skip_serializing, deserialize_with = "decode_file_source")]
            source: FileSource,
        },
    }
}

impl LockEntryKind {
    /// Return the validated source carried by this pin's mode.
    pub fn source(&self) -> ProviderSource {
        match self {
            Self::Version { source, .. } | Self::RegistryRevision { source, .. } => {
                ProviderSource::Remote(RemoteSource::Registry(source.clone()))
            }
            Self::GithubRelease { source, .. } | Self::Revision { source, .. } => {
                ProviderSource::Remote(RemoteSource::GithubDirect(source.clone()))
            }
            Self::File { source } => ProviderSource::File(source.clone()),
        }
    }

    /// The concrete published version this entry pins, for modes that have one.
    fn resolved_version(&self) -> Option<Cow<'_, str>> {
        match self {
            LockEntryKind::Version {
                source: _,
                version,
                constraint: _,
            }
            | LockEntryKind::RegistryRevision {
                source: _,
                revision: _,
                version,
            } => Some(Cow::Borrowed(version)),
            LockEntryKind::GithubRelease {
                source: _,
                version,
                tag: _,
                asset_id: _,
                constraint: _,
            } => Some(Cow::Owned(version.to_string())),
            LockEntryKind::Revision {
                source: _,
                revision: _,
                resolved_sha: _,
                artifact_id: _,
            }
            | LockEntryKind::File { .. } => None,
        }
    }

    fn resolution_slot(&self) -> LockEntryResolutionSlot<'_> {
        match self {
            Self::Version {
                source: _,
                version: _,
                constraint,
            } => LockEntryResolutionSlot::Version(constraint.as_deref()),
            Self::GithubRelease {
                source: _,
                version: _,
                tag: _,
                asset_id: _,
                constraint,
            } => LockEntryResolutionSlot::GithubRelease(constraint.as_deref()),
            Self::Revision {
                source: _,
                revision,
                resolved_sha: _,
                artifact_id: _,
            } => LockEntryResolutionSlot::Revision(revision),
            Self::RegistryRevision {
                source: _,
                revision,
                version: _,
            } => LockEntryResolutionSlot::RegistryRevision(revision),
            Self::File { .. } => LockEntryResolutionSlot::File,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockEntryResolutionSlot<'a> {
    Version(Option<&'a str>),
    GithubRelease(Option<&'a str>),
    Revision(&'a str),
    RegistryRevision(&'a str),
    File,
}

/// Uninhabited marker for an entry that cannot carry registry metadata.
#[derive(Debug, Clone, Serialize)]
pub enum NoRegistryLock {}

/// A single provider entry in carina-providers.lock.
#[derive(Debug, Clone)]
pub struct LockEntry<R = NoRegistryLock> {
    pub name: String,
    pub kind: LockEntryKind,
    pub sha256: String,
    pub registry: Option<R>,
}

impl<R> LockEntry<R> {
    /// The canonical source spelling, derived from this entry's typed pin.
    pub fn source(&self) -> String {
        self.kind.source().to_string()
    }
}

impl<R: Serialize> Serialize for LockEntry<R> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // Keep source before mode, preserving the existing lock-file bytes.
        // Its value comes exclusively from the typed source inside kind.
        #[derive(Serialize)]
        struct Entry<'a, R> {
            name: &'a str,
            source: String,
            #[serde(flatten)]
            kind: &'a LockEntryKind,
            sha256: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            registry: &'a Option<R>,
        }
        Entry {
            name: &self.name,
            source: self.source(),
            kind: &self.kind,
            sha256: &self.sha256,
            registry: &self.registry,
        }
        .serialize(serializer)
    }
}

impl LockEntry<NoRegistryLock> {
    fn into_stored(self) -> LockEntry<RegistryLock> {
        let registry = match self.registry {
            None => None,
            Some(uninhabited) => match uninhabited {},
        };
        LockEntry {
            name: self.name,
            kind: self.kind,
            sha256: self.sha256,
            registry,
        }
    }
}

/// A registry hostname normalized once at the lock-file boundary.
///
/// Registry host map keys and provider references both use this type, so case
/// differences cannot make a host record appear missing after decoding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CanonicalRegistryHostname(String);

impl CanonicalRegistryHostname {
    fn new(mut hostname: String) -> Self {
        hostname.make_ascii_lowercase();
        Self(hostname)
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for CanonicalRegistryHostname {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for CanonicalRegistryHostname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<String> for CanonicalRegistryHostname {
    fn from(hostname: String) -> Self {
        Self::new(hostname)
    }
}

impl From<&str> for CanonicalRegistryHostname {
    fn from(hostname: &str) -> Self {
        Self::new(hostname.to_owned())
    }
}

impl Serialize for CanonicalRegistryHostname {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CanonicalRegistryHostname {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        String::deserialize(deserializer).map(Self::new)
    }
}

/// Registry-only pinning metadata. Kept outside [`LockEntryKind`] so the
/// version/revision/file shape remains a closed tagged enum.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(into = "RegistryLockSerde")]
pub struct RegistryLock {
    resolved_hostname: CanonicalRegistryHostname,
    /// The greatest fully validated sequence observed for this source. This is
    /// durable across downstream failures but is not a rollback floor.
    sequence: RegistrySequence,
    sequence_anchor: RegistrySequenceAnchor,
    valid_until_present: bool,
    yanked_versions: YankedRegistryVersions,
    signature: RegistrySignatureProtection,
    transparency_log_present: bool,
}

const PROVIDERS_V1_DISCOVERY_FIELD: &str = "providers.v1";
const REGISTRY_DISCOVERY_PATH: &str = "/.well-known/carina.json";

mod unconsumed_discovery_values {
    use super::{BTreeMap, PROVIDERS_V1_DISCOVERY_FIELD, fmt};

    /// Discovery values retained for round-tripping but not consumed by this
    /// client. The map is deliberately opaque: adding a consumer requires an
    /// explicit API change here instead of an unnoticed lookup in retained
    /// material.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub(super) struct UnconsumedDiscoveryValues(BTreeMap<String, String>);

    #[derive(Debug)]
    pub(super) struct UnconsumedDiscoveryValuesError;

    impl fmt::Display for UnconsumedDiscoveryValuesError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                f,
                "unconsumed registry discovery values must not contain providers.v1"
            )
        }
    }

    impl std::error::Error for UnconsumedDiscoveryValuesError {}

    impl UnconsumedDiscoveryValues {
        pub(super) fn try_from_values(
            values: BTreeMap<String, String>,
        ) -> Result<Self, UnconsumedDiscoveryValuesError> {
            if values.contains_key(PROVIDERS_V1_DISCOVERY_FIELD) {
                return Err(UnconsumedDiscoveryValuesError);
            }
            Ok(Self(values))
        }

        pub(super) fn without_consumed(mut values: BTreeMap<String, String>) -> Self {
            values.remove(PROVIDERS_V1_DISCOVERY_FIELD);
            Self(values)
        }

        pub(super) fn extend_resolved_values<'a>(
            &'a self,
            resolved: &mut BTreeMap<&'a str, &'a str>,
        ) {
            resolved.extend(
                self.0
                    .iter()
                    .map(|(field, value)| (field.as_str(), value.as_str())),
            );
        }

        pub(super) fn into_values(self) -> BTreeMap<String, String> {
            self.0
        }

        pub(super) fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
    }
}

use unconsumed_discovery_values::{UnconsumedDiscoveryValues, UnconsumedDiscoveryValuesError};

/// The indivisible resolved discovery values pinned for one registry host.
///
/// The open map is intentional: values written by a newer client remain
/// representable and survive lock updates by an older client that does not
/// consume them yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryDiscoveryPin {
    api_base_url: String,
    additional: UnconsumedDiscoveryValues,
}

#[derive(Debug)]
enum RegistryDiscoveryPinError {
    MissingProvidersV1,
    InvalidApiBaseUrl {
        value: String,
        source: Option<url::ParseError>,
    },
}

impl fmt::Display for RegistryDiscoveryPinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingProvidersV1 => write!(
                f,
                "registry discovery values are missing required providers.v1"
            ),
            Self::InvalidApiBaseUrl { value, source } => {
                write!(
                    f,
                    "registry discovery providers.v1 pinned value must be an absolute HTTPS URL: {value:?}"
                )?;
                if let Some(source) = source {
                    write!(f, ": {source}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for RegistryDiscoveryPinError {}

impl RegistryDiscoveryPin {
    fn from_values(values: BTreeMap<String, String>) -> Result<Self, RegistryDiscoveryPinError> {
        let api_base_url = values
            .get(PROVIDERS_V1_DISCOVERY_FIELD)
            .cloned()
            .ok_or(RegistryDiscoveryPinError::MissingProvidersV1)?;
        validate_persisted_api_base_url(&api_base_url)?;
        Ok(Self {
            api_base_url,
            additional: UnconsumedDiscoveryValues::without_consumed(values),
        })
    }

    fn into_values(self) -> BTreeMap<String, String> {
        let mut values = self.additional.into_values();
        values.insert(PROVIDERS_V1_DISCOVERY_FIELD.into(), self.api_base_url);
        values
    }

    fn resolved_values(&self) -> BTreeMap<&str, &str> {
        let mut values = BTreeMap::new();
        self.additional.extend_resolved_values(&mut values);
        values.insert(PROVIDERS_V1_DISCOVERY_FIELD, &self.api_base_url);
        values
    }

    fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    fn consumed_values(&self) -> Self {
        Self {
            api_base_url: self.api_base_url.clone(),
            additional: UnconsumedDiscoveryValues::default(),
        }
    }

    /// Iterate over the concrete discovery values held by this pin.
    pub fn values(&self) -> impl Iterator<Item = (&str, &str)> {
        self.resolved_values().into_iter()
    }
}

impl Serialize for RegistryDiscoveryPin {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.resolved_values().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RegistryDiscoveryPin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let values = BTreeMap::<String, String>::deserialize(deserializer)?;
        Self::from_values(values).map_err(serde::de::Error::custom)
    }
}

/// A host either has its currently consumed discovery values pinned, is
/// explicitly awaiting first contact after an operator-authorized re-pin, or
/// is blocked until an operator authorizes discarding a migrated legacy pin.
/// Opaque values retained from newer clients remain carried where applicable.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RegistryDiscoveryPinState {
    Pinned(RegistryDiscoveryPin),
    Unpinned(UnconsumedDiscoveryValues),
    MigrationPendingAuthorization(LegacyRegistryDiscoveryPins),
}

/// The only host states that registry discovery is allowed to consume.
///
/// Constructing this view rejects migration-pending state, so resolution
/// cannot accidentally treat migration as an operator-authorized re-pin.
enum AuthorizedRegistryDiscoveryState<'a> {
    Pinned(&'a RegistryDiscoveryPin),
    Unpinned(&'a UnconsumedDiscoveryValues),
}

impl AuthorizedRegistryDiscoveryState<'_> {
    fn pin(&self) -> Option<&RegistryDiscoveryPin> {
        match self {
            Self::Pinned(pin) => Some(pin),
            Self::Unpinned(_) => None,
        }
    }

    fn additional_values(&self) -> &UnconsumedDiscoveryValues {
        match self {
            Self::Pinned(pin) => &pin.additional,
            Self::Unpinned(additional) => additional,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(into = "RegistryHostLockSerde")]
struct RegistryHostLock {
    discovery: RegistryDiscoveryPinState,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryHostLockSerde {
    discovery_pin_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discovery_values: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    migration_pending_discovery_pins: Option<LegacyRegistryDiscoveryPins>,
    /// Read-only compatibility alias written before pending state became a set.
    #[serde(default, skip_serializing)]
    migration_pending_discovery_pin: Option<LegacyRegistryDiscoveryPin>,
}

#[derive(Debug)]
enum RegistryHostLockError {
    Inconsistent,
    InvalidDiscoveryPin(RegistryDiscoveryPinError),
    InvalidUnconsumedDiscoveryValues(UnconsumedDiscoveryValuesError),
}

impl fmt::Display for RegistryHostLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inconsistent => write!(
                f,
                "registry host lock is inconsistent: providers.v1 must be present in discovery_values exactly when discovery_pin_present is true; migration_pending_discovery_pins (or its legacy single-pin alias) is valid only as the sole discovery material while discovery_pin_present is false; other discovery values may remain in an ordinary unpinned state"
            ),
            Self::InvalidDiscoveryPin(error) => error.fmt(f),
            Self::InvalidUnconsumedDiscoveryValues(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RegistryHostLockError {}

impl RegistryHostLock {
    fn pinned(pin: RegistryDiscoveryPin) -> Self {
        Self {
            discovery: RegistryDiscoveryPinState::Pinned(pin),
        }
    }

    fn authorized_discovery(
        &self,
    ) -> Result<AuthorizedRegistryDiscoveryState<'_>, &LegacyRegistryDiscoveryPins> {
        match &self.discovery {
            RegistryDiscoveryPinState::Pinned(pin) => {
                Ok(AuthorizedRegistryDiscoveryState::Pinned(pin))
            }
            RegistryDiscoveryPinState::Unpinned(additional) => {
                Ok(AuthorizedRegistryDiscoveryState::Unpinned(additional))
            }
            RegistryDiscoveryPinState::MigrationPendingAuthorization(pin) => Err(pin),
        }
    }

    #[cfg(test)]
    fn pin_for_test(&self) -> Option<&RegistryDiscoveryPin> {
        match &self.discovery {
            RegistryDiscoveryPinState::Pinned(pin) => Some(pin),
            RegistryDiscoveryPinState::Unpinned(_)
            | RegistryDiscoveryPinState::MigrationPendingAuthorization(_) => None,
        }
    }
}

impl TryFrom<RegistryHostLockSerde> for RegistryHostLock {
    type Error = RegistryHostLockError;

    fn try_from(value: RegistryHostLockSerde) -> Result<Self, Self::Error> {
        let discovery = match (
            value.discovery_pin_present,
            value.discovery_values,
            value.migration_pending_discovery_pins,
            value.migration_pending_discovery_pin,
        ) {
            (true, Some(values), None, None) => RegistryDiscoveryPinState::Pinned(
                RegistryDiscoveryPin::from_values(values)
                    .map_err(RegistryHostLockError::InvalidDiscoveryPin)?,
            ),
            (false, None, None, None) => {
                RegistryDiscoveryPinState::Unpinned(UnconsumedDiscoveryValues::default())
            }
            (false, Some(additional), None, None) => RegistryDiscoveryPinState::Unpinned(
                UnconsumedDiscoveryValues::try_from_values(additional)
                    .map_err(RegistryHostLockError::InvalidUnconsumedDiscoveryValues)?,
            ),
            (false, None, Some(pins), None) => {
                RegistryDiscoveryPinState::MigrationPendingAuthorization(pins)
            }
            (false, None, None, Some(pin)) => {
                RegistryDiscoveryPinState::MigrationPendingAuthorization(pin.into())
            }
            _ => return Err(RegistryHostLockError::Inconsistent),
        };
        Ok(Self { discovery })
    }
}

impl From<RegistryHostLock> for RegistryHostLockSerde {
    fn from(value: RegistryHostLock) -> Self {
        match value.discovery {
            RegistryDiscoveryPinState::Pinned(pin) => Self {
                discovery_pin_present: true,
                discovery_values: Some(pin.into_values()),
                migration_pending_discovery_pins: None,
                migration_pending_discovery_pin: None,
            },
            RegistryDiscoveryPinState::Unpinned(additional) => Self {
                discovery_pin_present: false,
                discovery_values: if additional.is_empty() {
                    None
                } else {
                    Some(additional.into_values())
                },
                migration_pending_discovery_pins: None,
                migration_pending_discovery_pin: None,
            },
            RegistryDiscoveryPinState::MigrationPendingAuthorization(pins) => Self {
                discovery_pin_present: false,
                discovery_values: None,
                migration_pending_discovery_pins: Some(pins),
                migration_pending_discovery_pin: None,
            },
        }
    }
}

impl<'de> Deserialize<'de> for RegistryHostLock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        RegistryHostLockSerde::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

/// Pending discovery material retained in a v5 lock after an older Carina
/// migrated it. Only the v5 decoder can restore this state; current discovery
/// pins record the resolved value map rather than a document hash.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct LegacyRegistryDiscoveryPin {
    api_base_url: String,
    discovery_sha256: String,
}

/// Distinct legacy discovery pins retained for one registry host.
///
/// The set is non-empty by construction: an empty host has ordinary unpinned
/// discovery state instead of migration-pending state.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(transparent)]
struct LegacyRegistryDiscoveryPins(BTreeSet<LegacyRegistryDiscoveryPin>);

impl LegacyRegistryDiscoveryPins {
    fn iter(&self) -> impl ExactSizeIterator<Item = &LegacyRegistryDiscoveryPin> {
        self.0.iter()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl From<LegacyRegistryDiscoveryPin> for LegacyRegistryDiscoveryPins {
    fn from(pin: LegacyRegistryDiscoveryPin) -> Self {
        Self(BTreeSet::from([pin]))
    }
}

impl<'de> Deserialize<'de> for LegacyRegistryDiscoveryPins {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let pins = BTreeSet::deserialize(deserializer)?;
        if pins.is_empty() {
            return Err(serde::de::Error::custom(
                "migration_pending_discovery_pins must not be empty",
            ));
        }
        Ok(Self(pins))
    }
}

/// Versions that this lock has observed as yanked. The resolver can only add
/// observations, so normal lock updates cannot remove a recorded yank.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct YankedRegistryVersions(BTreeSet<String>);

impl YankedRegistryVersions {
    pub fn contains(&self, version: &str) -> bool {
        self.0.contains(version)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn from_serialized(versions: BTreeSet<String>) -> Self {
        Self(versions)
    }

    fn into_serialized(self) -> BTreeSet<String> {
        self.0
    }

    fn with_observed(mut self, versions: &[RegistryVersion]) -> Self {
        self.0.extend(
            versions
                .iter()
                .filter(|version| version.yanked)
                .map(|version| version.version.clone()),
        );
        self
    }

    fn union(mut self, other: &Self) -> Self {
        self.0.extend(other.0.iter().cloned());
        self
    }

    fn stripped_from(&self, versions: &[RegistryVersion]) -> Vec<String> {
        self.0
            .iter()
            .filter(|known_yanked| {
                let is_present = versions
                    .iter()
                    .any(|version| version.version == known_yanked.as_str());
                let is_still_yanked = versions
                    .iter()
                    .any(|version| version.version == known_yanked.as_str() && version.yanked);
                is_present && !is_still_yanked
            })
            .cloned()
            .collect()
    }
}

/// Security observations made before a provider has a registry lock entry to
/// carry them. An entry moves out of this map as soon as the provider is
/// pinned, keeping each source's ratchets in exactly one persisted location.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
struct UnpinnedRegistryRatchets(BTreeMap<String, RegistryRatchets>);

impl UnpinnedRegistryRatchets {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn get(&self, source: &str) -> Option<&RegistryRatchets> {
        self.0.get(source)
    }

    fn merge(
        &mut self,
        source: String,
        ratchets: RegistryRatchets,
    ) -> Result<(), RegistryIdentityPinConflict> {
        match self.0.entry(source) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(ratchets);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let merged = entry.get().clone().merge(&ratchets)?;
                entry.insert(merged);
            }
        }
        Ok(())
    }

    fn remove(&mut self, source: &str) -> Option<RegistryRatchets> {
        self.0.remove(source)
    }

    fn into_canonical(self) -> Result<Self, RegistryIdentityPinConflictRecord> {
        let mut canonical = Self::default();
        for (source, ratchets) in self.0 {
            let provider = canonical_lock_source(&source);
            canonical
                .merge(provider.clone(), ratchets)
                .map_err(|source| RegistryIdentityPinConflictRecord { provider, source })?;
        }
        Ok(canonical)
    }
}

/// Whether a fully validated registry listing carried a sequence observation.
/// The contradictory `present = true, value = None` state cannot be constructed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrySequence {
    Absent,
    Present(u64),
}

/// The anti-rollback sequence established by a successful provider resolve.
/// This state exists only on a pinned [`RegistryLock`]; a pre-pin observation
/// cannot represent either a rollback floor or a pending reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistrySequenceAnchor {
    Unestablished,
    /// An explicit re-bootstrap was committed, but no subsequent resolution
    /// has successfully established (or consumed the absence of) an anchor.
    ResetPending,
    Established(u64),
}

/// The persisted state seen before validating a registry listing. Unlike an
/// anchor alone, this distinguishes a source with no lock record from an
/// existing source whose first sequence-less resolution already completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistrySequencePreviousState {
    FirstContact,
    Unestablished,
    ResetPending,
    Established(u64),
}

/// Signature protection recorded for a registry provider. The signature
/// requirement is a monotonic ratchet, while the identity pin can be cleared
/// explicitly so the next signed artifact establishes a replacement pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistrySignatureProtection {
    NotRequired,
    Required(SignerPinState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseChannel {
    Stable,
    Prerelease,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePin {
    pub oidc_issuer: String,
    pub repository_owner_id: String,
    pub repository_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowPin(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowPins {
    Stable(WorkflowPin),
    Prerelease(WorkflowPin),
    Both {
        stable: WorkflowPin,
        prerelease: WorkflowPin,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentSignerPins {
    pub source: SourcePin,
    pub workflows: WorkflowPins,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignerPinState {
    Unpinned,
    Current(CurrentSignerPins),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ListedVersion {
    raw: String,
    parsed: Version,
}

impl ListedVersion {
    fn parse(raw: &str) -> Result<Self, String> {
        let parsed = Version::parse(raw)
            .map_err(|error| format!("Registry returned invalid version {raw:?}: {error}"))?;
        Ok(Self {
            raw: raw.to_string(),
            parsed,
        })
    }

    fn channel(&self) -> ReleaseChannel {
        if self.parsed.pre.is_empty() {
            ReleaseChannel::Stable
        } else {
            ReleaseChannel::Prerelease
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SignerTransition {
    Unchanged,
    FirstContact,
    ChannelPinned(ReleaseChannel),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SignerAcceptance {
    next: SignerPinState,
    transition: SignerTransition,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SignerRejection {
    StableSourceRef {
        expected: String,
        actual: String,
    },
    SourceMismatch {
        expected: Box<SourcePin>,
        actual: Box<SourcePin>,
    },
    Workflow {
        channel: ReleaseChannel,
        expected: WorkflowPin,
        actual: WorkflowPin,
    },
}

impl fmt::Display for SignerRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StableSourceRef { expected, actual } => write!(
                f,
                "stable provider certificate source ref mismatch: expected {expected:?}, got {actual:?}"
            ),
            Self::SourceMismatch { expected, actual } => write!(
                f,
                "certificate source differs from the lock pin: expected {expected:?}, got {actual:?}"
            ),
            Self::Workflow {
                channel,
                expected,
                actual,
            } => write!(
                f,
                "certificate workflow for {channel:?} differs from the lock pin: expected {:?}, got {:?}",
                expected.0, actual.0
            ),
        }
    }
}

fn decide_signer(
    expected: &SignerPinState,
    identity: &signing::VerifiedSignerIdentity,
    version: &ListedVersion,
) -> Result<SignerAcceptance, SignerRejection> {
    let channel = version.channel();
    if channel == ReleaseChannel::Stable {
        let expected_ref = format!("refs/tags/v{}", version.raw);
        if identity.source_ref() != expected_ref {
            return Err(SignerRejection::StableSourceRef {
                expected: expected_ref,
                actual: identity.source_ref().to_string(),
            });
        }
    }

    let source = SourcePin {
        oidc_issuer: identity.source().oidc_issuer.clone(),
        repository_owner_id: identity.source().repository_owner_id.clone(),
        repository_id: identity.source().repository_id.clone(),
    };
    let workflow = WorkflowPin(identity.workflow().to_string());

    match expected {
        SignerPinState::Unpinned => Ok(SignerAcceptance {
            next: SignerPinState::Current(CurrentSignerPins {
                source,
                workflows: WorkflowPins::for_channel(channel, workflow),
            }),
            transition: SignerTransition::FirstContact,
        }),
        SignerPinState::Current(pins) => {
            if pins.source != source {
                return Err(SignerRejection::SourceMismatch {
                    expected: Box::new(pins.source.clone()),
                    actual: Box::new(source),
                });
            }
            match pins.workflows.workflow_for(channel) {
                Some(expected_workflow) if expected_workflow != &workflow => {
                    Err(SignerRejection::Workflow {
                        channel,
                        expected: expected_workflow.clone(),
                        actual: workflow,
                    })
                }
                Some(_) => Ok(SignerAcceptance {
                    next: expected.clone(),
                    transition: SignerTransition::Unchanged,
                }),
                None => Ok(SignerAcceptance {
                    next: SignerPinState::Current(CurrentSignerPins {
                        source: pins.source.clone(),
                        workflows: pins.workflows.clone().with_channel(channel, workflow),
                    }),
                    transition: SignerTransition::ChannelPinned(channel),
                }),
            }
        }
    }
}

impl WorkflowPins {
    fn for_channel(channel: ReleaseChannel, workflow: WorkflowPin) -> Self {
        match channel {
            ReleaseChannel::Stable => Self::Stable(workflow),
            ReleaseChannel::Prerelease => Self::Prerelease(workflow),
        }
    }

    fn workflow_for(&self, channel: ReleaseChannel) -> Option<&WorkflowPin> {
        match (self, channel) {
            (Self::Stable(workflow), ReleaseChannel::Stable)
            | (Self::Prerelease(workflow), ReleaseChannel::Prerelease) => Some(workflow),
            (Self::Both { stable, .. }, ReleaseChannel::Stable) => Some(stable),
            (Self::Both { prerelease, .. }, ReleaseChannel::Prerelease) => Some(prerelease),
            (Self::Stable(_), ReleaseChannel::Prerelease)
            | (Self::Prerelease(_), ReleaseChannel::Stable) => None,
        }
    }

    fn with_channel(self, channel: ReleaseChannel, workflow: WorkflowPin) -> Self {
        match (self, channel) {
            (Self::Stable(stable), ReleaseChannel::Prerelease) => Self::Both {
                stable,
                prerelease: workflow,
            },
            (Self::Prerelease(prerelease), ReleaseChannel::Stable) => Self::Both {
                stable: workflow,
                prerelease,
            },
            (existing, _) => existing,
        }
    }

    fn into_options(self) -> (Option<String>, Option<String>) {
        match self {
            Self::Stable(stable) => (Some(stable.0), None),
            Self::Prerelease(prerelease) => (None, Some(prerelease.0)),
            Self::Both { stable, prerelease } => (Some(stable.0), Some(prerelease.0)),
        }
    }

    fn merge(&self, other: &Self) -> Option<Self> {
        let stable = merge_optional_workflow(
            self.workflow_for(ReleaseChannel::Stable),
            other.workflow_for(ReleaseChannel::Stable),
        )?;
        let prerelease = merge_optional_workflow(
            self.workflow_for(ReleaseChannel::Prerelease),
            other.workflow_for(ReleaseChannel::Prerelease),
        )?;
        match (stable, prerelease) {
            (Some(stable), Some(prerelease)) => Some(Self::Both { stable, prerelease }),
            (Some(stable), None) => Some(Self::Stable(stable)),
            (None, Some(prerelease)) => Some(Self::Prerelease(prerelease)),
            (None, None) => None,
        }
    }
}

fn merge_optional_workflow(
    left: Option<&WorkflowPin>,
    right: Option<&WorkflowPin>,
) -> Option<Option<WorkflowPin>> {
    match (left, right) {
        (Some(left), Some(right)) if left != right => None,
        (Some(workflow), Some(_) | None) | (None, Some(workflow)) => Some(Some(workflow.clone())),
        (None, None) => Some(None),
    }
}

impl CurrentSignerPins {
    fn merge(self, other: Self) -> Result<Self, RegistryIdentityPinConflict> {
        if self.source == other.source
            && let Some(workflows) = self.workflows.merge(&other.workflows)
        {
            return Ok(Self {
                source: self.source,
                workflows,
            });
        }
        Err(RegistryIdentityPinConflict {
            left: Box::new(self),
            right: Box::new(other),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryIdentityPinConflict {
    pub left: Box<CurrentSignerPins>,
    pub right: Box<CurrentSignerPins>,
}

#[derive(Debug)]
struct RegistryIdentityPinConflictRecord {
    provider: String,
    source: RegistryIdentityPinConflict,
}

impl fmt::Display for RegistryIdentityPinConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "conflicting registry signer pins: {:?} and {:?}",
            self.left, self.right
        )
    }
}

impl std::error::Error for RegistryIdentityPinConflict {}

/// Freshness values discarded by an explicit registry re-bootstrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistryFreshness {
    pub sequence: Option<u64>,
    pub sequence_anchor: Option<u64>,
}

enum RegistryRecoveryTarget<R> {
    Pinned {
        index: usize,
        sequence_anchor: RegistrySequenceAnchor,
        state: R,
    },
    Unpinned {
        state: R,
    },
}

impl<R> RegistryRecoveryTarget<R> {
    fn state(&self) -> &R {
        match self {
            Self::Pinned { state, .. } | Self::Unpinned { state } => state,
        }
    }

    fn sequence_anchor(&self) -> Option<RegistrySequenceAnchor> {
        match self {
            Self::Pinned {
                sequence_anchor, ..
            } => Some(*sequence_anchor),
            Self::Unpinned { .. } => None,
        }
    }

    fn map_state<S>(self, map: impl FnOnce(R) -> S) -> RegistryRecoveryTarget<S> {
        match self {
            Self::Pinned {
                index,
                sequence_anchor,
                state,
            } => RegistryRecoveryTarget::Pinned {
                index,
                sequence_anchor,
                state: map(state),
            },
            Self::Unpinned { state } => RegistryRecoveryTarget::Unpinned { state: map(state) },
        }
    }

    fn try_map_state<S, E>(
        self,
        map: impl FnOnce(R) -> Result<S, E>,
    ) -> Result<RegistryRecoveryTarget<S>, E> {
        match self {
            Self::Pinned {
                index,
                sequence_anchor,
                state,
            } => Ok(RegistryRecoveryTarget::Pinned {
                index,
                sequence_anchor,
                state: map(state)?,
            }),
            Self::Unpinned { state } => Ok(RegistryRecoveryTarget::Unpinned { state: map(state)? }),
        }
    }
}

/// Failure to inspect or mutate registry provider or host recovery state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryLockRecoveryError {
    InvalidProvider { provider: String, reason: String },
    NotRegistryProvider { provider: String },
    ProviderStateNotFound { provider: String },
    RegistryHostStateNotFound { host: String },
    DiscoveryAlreadyUnpinned { host: String },
    SignatureNotRequired { provider: String },
    IdentityAlreadyUnpinned { provider: String },
    IdentityPinConflict(RegistryIdentityPinConflict),
}

impl fmt::Display for RegistryLockRecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProvider { provider, reason } => {
                write!(f, "Invalid registry provider {provider:?}: {reason}")
            }
            Self::NotRegistryProvider { provider } => write!(
                f,
                "Provider {provider:?} is not registry-hosted; provider recovery operations apply only to [hostname/]namespace/name sources"
            ),
            Self::ProviderStateNotFound { provider } => write!(
                f,
                "No registry security state for provider {provider:?} was found in carina-providers.lock"
            ),
            Self::RegistryHostStateNotFound { host } => write!(
                f,
                "No registry discovery state for host {host:?} was found in carina-providers.lock"
            ),
            Self::DiscoveryAlreadyUnpinned { host } => write!(
                f,
                "Registry host {host:?} is already awaiting a new discovery pin"
            ),
            Self::SignatureNotRequired { provider } => write!(
                f,
                "Registry provider {provider:?} has no ratcheted signature requirement or identity pin to replace"
            ),
            Self::IdentityAlreadyUnpinned { provider } => write!(
                f,
                "Registry provider {provider:?} already requires a signature and is awaiting a new identity pin"
            ),
            Self::IdentityPinConflict(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RegistryLockRecoveryError {}

/// Durable security observations for one registry source. Sequence anchors
/// are deliberately absent: only a successfully pinned [`RegistryLock`] can
/// carry an anti-rollback reference point or a pending reset marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(into = "RegistryRatchetsSerde")]
struct RegistryRatchets {
    sequence: RegistrySequence,
    valid_until_present: bool,
    yanked_versions: YankedRegistryVersions,
    signature: RegistrySignatureProtection,
    transparency_log_present: bool,
}

struct ResolvedRegistryRecovery {
    source_key: String,
    target: RegistryRecoveryTarget<RegistryRatchets>,
}

struct RegistryIdentityRepinState {
    pin: CurrentSignerPins,
    residual: RegistryIdentityRepinResidual,
}

struct RegistryIdentityRepinResidual {
    sequence: RegistrySequence,
    valid_until_present: bool,
    yanked_versions: YankedRegistryVersions,
    transparency_log_present: bool,
}

struct RegistryRebootstrapState {
    sequence: RegistrySequence,
    residual: RegistryRebootstrapResidual,
}

struct RegistryRebootstrapResidual {
    valid_until_present: bool,
    yanked_versions: YankedRegistryVersions,
    signature: RegistrySignatureProtection,
    transparency_log_present: bool,
}

impl Default for RegistryRatchets {
    fn default() -> Self {
        Self {
            sequence: RegistrySequence::Absent,
            valid_until_present: false,
            yanked_versions: YankedRegistryVersions::default(),
            signature: RegistrySignatureProtection::NotRequired,
            transparency_log_present: false,
        }
    }
}

impl RegistryRatchets {
    fn merge(mut self, other: &Self) -> Result<Self, RegistryIdentityPinConflict> {
        let signature = self.signature.merge(&other.signature)?;
        self.sequence = match (self.sequence.value(), other.sequence.value()) {
            (Some(left), Some(right)) => RegistrySequence::Present(left.max(right)),
            (None, Some(sequence)) => RegistrySequence::Present(sequence),
            (Some(sequence), None) => RegistrySequence::Present(sequence),
            (None, None) => RegistrySequence::Absent,
        };
        self.valid_until_present |= other.valid_until_present;
        self.yanked_versions = self.yanked_versions.union(&other.yanked_versions);
        self.signature = signature;
        self.transparency_log_present |= other.transparency_log_present;
        Ok(self)
    }

    fn merge_into_registry(
        self,
        registry: &mut RegistryLock,
    ) -> Result<(), RegistryIdentityPinConflict> {
        let merged = RegistryRatchets::from(&*registry).merge(&self)?;
        let Self {
            sequence,
            valid_until_present,
            yanked_versions,
            signature,
            transparency_log_present,
        } = merged;
        registry.sequence = sequence;
        registry.valid_until_present = valid_until_present;
        registry.yanked_versions = yanked_versions;
        registry.signature = signature;
        registry.transparency_log_present = transparency_log_present;
        Ok(())
    }

    fn into_identity_repin_state(
        self,
        provider: String,
    ) -> Result<RegistryIdentityRepinState, RegistryLockRecoveryError> {
        let Self {
            sequence,
            valid_until_present,
            yanked_versions,
            signature,
            transparency_log_present,
        } = self;
        let pin = match signature {
            RegistrySignatureProtection::Required(SignerPinState::Current(pins)) => pins,
            RegistrySignatureProtection::Required(SignerPinState::Unpinned) => {
                return Err(RegistryLockRecoveryError::IdentityAlreadyUnpinned { provider });
            }
            RegistrySignatureProtection::NotRequired => {
                return Err(RegistryLockRecoveryError::SignatureNotRequired { provider });
            }
        };
        Ok(RegistryIdentityRepinState {
            pin,
            residual: RegistryIdentityRepinResidual {
                sequence,
                valid_until_present,
                yanked_versions,
                transparency_log_present,
            },
        })
    }

    fn into_rebootstrap_state(self) -> RegistryRebootstrapState {
        let Self {
            sequence,
            valid_until_present,
            yanked_versions,
            signature,
            transparency_log_present,
        } = self;
        RegistryRebootstrapState {
            sequence,
            residual: RegistryRebootstrapResidual {
                valid_until_present,
                yanked_versions,
                signature,
                transparency_log_present,
            },
        }
    }
}

impl RegistryIdentityRepinResidual {
    fn into_ratchets(self) -> RegistryRatchets {
        RegistryRatchets {
            sequence: self.sequence,
            valid_until_present: self.valid_until_present,
            yanked_versions: self.yanked_versions,
            signature: RegistrySignatureProtection::Required(SignerPinState::Unpinned),
            transparency_log_present: self.transparency_log_present,
        }
    }

    fn apply_to_registry(self, registry: &mut RegistryLock) {
        let RegistryRatchets {
            sequence,
            valid_until_present,
            yanked_versions,
            signature,
            transparency_log_present,
        } = self.into_ratchets();
        registry.sequence = sequence;
        registry.valid_until_present = valid_until_present;
        registry.yanked_versions = yanked_versions;
        registry.signature = signature;
        registry.transparency_log_present = transparency_log_present;
    }
}

impl RegistryRebootstrapResidual {
    fn into_ratchets(self) -> RegistryRatchets {
        RegistryRatchets {
            sequence: RegistrySequence::Absent,
            valid_until_present: self.valid_until_present,
            yanked_versions: self.yanked_versions,
            signature: self.signature,
            transparency_log_present: self.transparency_log_present,
        }
    }

    fn apply_to_registry(self, registry: &mut RegistryLock) {
        let RegistryRatchets {
            sequence,
            valid_until_present,
            yanked_versions,
            signature,
            transparency_log_present,
        } = self.into_ratchets();
        registry.sequence = sequence;
        registry.valid_until_present = valid_until_present;
        registry.yanked_versions = yanked_versions;
        registry.signature = signature;
        registry.transparency_log_present = transparency_log_present;
    }
}

impl UnpinnedRegistryRatchets {
    fn commit_identity_repin(
        &mut self,
        source: &str,
        residual: RegistryIdentityRepinResidual,
    ) -> bool {
        let Some(ratchets) = self.0.get_mut(source) else {
            return false;
        };
        *ratchets = residual.into_ratchets();
        true
    }

    fn commit_rebootstrap(&mut self, source: &str, residual: RegistryRebootstrapResidual) -> bool {
        let Some(ratchets) = self.0.get_mut(source) else {
            return false;
        };
        *ratchets = residual.into_ratchets();
        true
    }
}

impl From<&RegistryLock> for RegistryRatchets {
    fn from(registry: &RegistryLock) -> Self {
        Self {
            sequence: registry.sequence.clone(),
            valid_until_present: registry.valid_until_present,
            yanked_versions: registry.yanked_versions.clone(),
            signature: registry.signature.clone(),
            transparency_log_present: registry.transparency_log_present,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RegistrySignatureStateSerde {
    NotRequired,
    RequiredUnpinned,
    RequiredCurrent,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistrySignatureProtectionSerde {
    signature_state: RegistrySignatureStateSerde,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_oidc_issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_repository_owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_repository_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stable_workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prerelease_workflow: Option<String>,
}

impl TryFrom<RegistrySignatureProtectionSerde> for RegistrySignatureProtection {
    type Error = RegistryLockError;

    fn try_from(value: RegistrySignatureProtectionSerde) -> Result<Self, Self::Error> {
        let RegistrySignatureProtectionSerde {
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
        } = value;
        let has_current = source_oidc_issuer.is_some()
            || source_repository_owner_id.is_some()
            || source_repository_id.is_some()
            || stable_workflow.is_some()
            || prerelease_workflow.is_some();
        let state = match signature_state {
            RegistrySignatureStateSerde::NotRequired if !has_current => {
                return Ok(Self::NotRequired);
            }
            RegistrySignatureStateSerde::RequiredUnpinned if !has_current => {
                SignerPinState::Unpinned
            }
            RegistrySignatureStateSerde::RequiredCurrent => {
                let (Some(oidc_issuer), Some(repository_owner_id), Some(repository_id)) = (
                    source_oidc_issuer,
                    source_repository_owner_id,
                    source_repository_id,
                ) else {
                    return Err(RegistryLockError::InconsistentSignature);
                };
                let workflows = match (stable_workflow, prerelease_workflow) {
                    (Some(stable), Some(prerelease)) => WorkflowPins::Both {
                        stable: WorkflowPin(stable),
                        prerelease: WorkflowPin(prerelease),
                    },
                    (Some(stable), None) => WorkflowPins::Stable(WorkflowPin(stable)),
                    (None, Some(prerelease)) => WorkflowPins::Prerelease(WorkflowPin(prerelease)),
                    (None, None) => return Err(RegistryLockError::InconsistentSignature),
                };
                SignerPinState::Current(CurrentSignerPins {
                    source: SourcePin {
                        oidc_issuer,
                        repository_owner_id,
                        repository_id,
                    },
                    workflows,
                })
            }
            RegistrySignatureStateSerde::NotRequired
            | RegistrySignatureStateSerde::RequiredUnpinned => {
                return Err(RegistryLockError::InconsistentSignature);
            }
        };
        Ok(Self::Required(state))
    }
}

impl From<RegistrySignatureProtection> for RegistrySignatureProtectionSerde {
    fn from(value: RegistrySignatureProtection) -> Self {
        match value {
            RegistrySignatureProtection::NotRequired => Self {
                signature_state: RegistrySignatureStateSerde::NotRequired,
                source_oidc_issuer: None,
                source_repository_owner_id: None,
                source_repository_id: None,
                stable_workflow: None,
                prerelease_workflow: None,
            },
            RegistrySignatureProtection::Required(SignerPinState::Unpinned) => Self {
                signature_state: RegistrySignatureStateSerde::RequiredUnpinned,
                source_oidc_issuer: None,
                source_repository_owner_id: None,
                source_repository_id: None,
                stable_workflow: None,
                prerelease_workflow: None,
            },
            RegistrySignatureProtection::Required(SignerPinState::Current(pins)) => {
                let (stable_workflow, prerelease_workflow) = pins.workflows.into_options();
                Self {
                    signature_state: RegistrySignatureStateSerde::RequiredCurrent,
                    source_oidc_issuer: Some(pins.source.oidc_issuer),
                    source_repository_owner_id: Some(pins.source.repository_owner_id),
                    source_repository_id: Some(pins.source.repository_id),
                    stable_workflow,
                    prerelease_workflow,
                }
            }
        }
    }
}

impl Serialize for RegistrySignatureProtection {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        RegistrySignatureProtectionSerde::from(self.clone()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RegistrySignatureProtection {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        RegistrySignatureProtectionSerde::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

fn sequence_from_wire(
    present: bool,
    sequence: Option<u64>,
) -> Result<RegistrySequence, RegistryLockError> {
    match (present, sequence) {
        (false, None) => Ok(RegistrySequence::Absent),
        (true, Some(sequence)) => Ok(RegistrySequence::Present(sequence)),
        _ => Err(RegistryLockError::InconsistentSequence),
    }
}

fn sequence_anchor_from_wire(
    established: bool,
    reset_pending: bool,
    sequence: Option<u64>,
) -> Result<RegistrySequenceAnchor, RegistryLockError> {
    match (established, reset_pending, sequence) {
        (false, false, None) => Ok(RegistrySequenceAnchor::Unestablished),
        (false, true, None) => Ok(RegistrySequenceAnchor::ResetPending),
        (true, false, Some(sequence)) => Ok(RegistrySequenceAnchor::Established(sequence)),
        _ => Err(RegistryLockError::InconsistentSequence),
    }
}

fn sequence_anchor_to_wire(anchor: RegistrySequenceAnchor) -> (bool, bool, Option<u64>) {
    match anchor {
        RegistrySequenceAnchor::Unestablished => (false, false, None),
        RegistrySequenceAnchor::ResetPending => (false, true, None),
        RegistrySequenceAnchor::Established(sequence) => (true, false, Some(sequence)),
    }
}

fn validate_sequence_anchor(
    sequence: &RegistrySequence,
    anchor: RegistrySequenceAnchor,
) -> Result<(), RegistryLockError> {
    match (sequence, anchor) {
        (RegistrySequence::Absent, RegistrySequenceAnchor::Established(_)) => {
            Err(RegistryLockError::InconsistentSequence)
        }
        (RegistrySequence::Present(observed), RegistrySequenceAnchor::Established(anchor))
            if anchor > *observed =>
        {
            Err(RegistryLockError::InconsistentSequence)
        }
        (
            RegistrySequence::Absent | RegistrySequence::Present(_),
            RegistrySequenceAnchor::Unestablished | RegistrySequenceAnchor::ResetPending,
        )
        | (RegistrySequence::Present(_), RegistrySequenceAnchor::Established(_)) => Ok(()),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryRatchetsSerde {
    sequence_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sequence: Option<u64>,
    valid_until_present: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    yanked_versions: BTreeSet<String>,
    signature_state: RegistrySignatureStateSerde,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_oidc_issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_repository_owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_repository_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stable_workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prerelease_workflow: Option<String>,
    transparency_log_present: bool,
}

impl TryFrom<RegistryRatchetsSerde> for RegistryRatchets {
    type Error = RegistryLockError;

    fn try_from(value: RegistryRatchetsSerde) -> Result<Self, Self::Error> {
        let RegistryRatchetsSerde {
            sequence_present,
            sequence,
            valid_until_present,
            yanked_versions,
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
            transparency_log_present,
        } = value;
        let sequence = sequence_from_wire(sequence_present, sequence)?;
        let signature = RegistrySignatureProtectionSerde {
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
        }
        .try_into()?;
        Ok(Self {
            sequence,
            valid_until_present,
            yanked_versions: YankedRegistryVersions::from_serialized(yanked_versions),
            signature,
            transparency_log_present,
        })
    }
}

impl From<RegistryRatchets> for RegistryRatchetsSerde {
    fn from(value: RegistryRatchets) -> Self {
        let (sequence_present, sequence) = match value.sequence {
            RegistrySequence::Absent => (false, None),
            RegistrySequence::Present(sequence) => (true, Some(sequence)),
        };
        let RegistrySignatureProtectionSerde {
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
        } = value.signature.into();
        Self {
            sequence_present,
            sequence,
            valid_until_present: value.valid_until_present,
            yanked_versions: value.yanked_versions.into_serialized(),
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
            transparency_log_present: value.transparency_log_present,
        }
    }
}

impl<'de> Deserialize<'de> for RegistryRatchets {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        RegistryRatchetsSerde::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryLockSerde {
    resolved_hostname: CanonicalRegistryHostname,
    sequence_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sequence: Option<u64>,
    sequence_anchor_established: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    sequence_anchor_reset_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sequence_anchor: Option<u64>,
    valid_until_present: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    yanked_versions: BTreeSet<String>,
    signature_state: RegistrySignatureStateSerde,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_oidc_issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_repository_owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_repository_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stable_workflow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prerelease_workflow: Option<String>,
    transparency_log_present: bool,
}

impl TryFrom<RegistryLockSerde> for RegistryLock {
    type Error = RegistryLockError;

    fn try_from(value: RegistryLockSerde) -> Result<Self, Self::Error> {
        let RegistryLockSerde {
            resolved_hostname,
            sequence_present,
            sequence,
            sequence_anchor_established,
            sequence_anchor_reset_pending,
            sequence_anchor,
            valid_until_present,
            yanked_versions,
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
            transparency_log_present,
        } = value;
        let sequence = sequence_from_wire(sequence_present, sequence)?;
        let sequence_anchor = sequence_anchor_from_wire(
            sequence_anchor_established,
            sequence_anchor_reset_pending,
            sequence_anchor,
        )?;
        validate_sequence_anchor(&sequence, sequence_anchor)?;
        let signature = RegistrySignatureProtectionSerde {
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
        }
        .try_into()?;
        Ok(Self {
            resolved_hostname,
            sequence,
            sequence_anchor,
            valid_until_present,
            yanked_versions: YankedRegistryVersions::from_serialized(yanked_versions),
            signature,
            transparency_log_present,
        })
    }
}

impl From<RegistryLock> for RegistryLockSerde {
    fn from(value: RegistryLock) -> Self {
        let (sequence_present, sequence) = match value.sequence {
            RegistrySequence::Absent => (false, None),
            RegistrySequence::Present(sequence) => (true, Some(sequence)),
        };
        let (sequence_anchor_established, sequence_anchor_reset_pending, sequence_anchor) =
            sequence_anchor_to_wire(value.sequence_anchor);
        let RegistrySignatureProtectionSerde {
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
        } = value.signature.into();
        Self {
            resolved_hostname: value.resolved_hostname,
            sequence_present,
            sequence,
            sequence_anchor_established,
            sequence_anchor_reset_pending,
            sequence_anchor,
            valid_until_present: value.valid_until_present,
            yanked_versions: value.yanked_versions.into_serialized(),
            signature_state,
            source_oidc_issuer,
            source_repository_owner_id,
            source_repository_id,
            stable_workflow,
            prerelease_workflow,
            transparency_log_present: value.transparency_log_present,
        }
    }
}

#[derive(Debug)]
enum RegistryLockError {
    InconsistentSequence,
    InconsistentSignature,
}

impl fmt::Display for RegistryLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InconsistentSequence => write!(
                f,
                "registry lock is inconsistent: the sequence observation, reset-pending marker, and established sequence anchor must be encoded consistently, and an anchor cannot exceed its observation"
            ),
            Self::InconsistentSignature => write!(
                f,
                "registry lock is inconsistent: signer pins require exactly one source and at least one workflow"
            ),
        }
    }
}

impl std::error::Error for RegistryLockError {}

impl<'de> Deserialize<'de> for RegistryLock {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        RegistryLockSerde::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

impl RegistrySignatureProtection {
    fn is_required(&self) -> bool {
        matches!(self, Self::Required(_))
    }

    fn pin_state(&self) -> Option<&SignerPinState> {
        match self {
            Self::Required(state) => Some(state),
            Self::NotRequired => None,
        }
    }

    fn established_pins(&self) -> Option<CurrentSignerPins> {
        match self {
            Self::Required(SignerPinState::Current(pins)) => Some(pins.clone()),
            Self::NotRequired | Self::Required(SignerPinState::Unpinned) => None,
        }
    }

    fn merge(&self, other: &Self) -> Result<Self, RegistryIdentityPinConflict> {
        let required = self.is_required() || other.is_required();
        let pins = match (self.established_pins(), other.established_pins()) {
            (Some(left), Some(right)) => Some(left.merge(right)?),
            (Some(pin), None) | (None, Some(pin)) => Some(pin),
            (None, None) => None,
        };
        Ok(match pins {
            Some(pins) => Self::Required(SignerPinState::Current(pins)),
            None if required => Self::Required(SignerPinState::Unpinned),
            None => Self::NotRequired,
        })
    }
}

impl RegistrySequence {
    fn value(&self) -> Option<u64> {
        match self {
            Self::Absent => None,
            Self::Present(sequence) => Some(*sequence),
        }
    }
}

impl RegistrySequenceAnchor {
    fn value(self) -> Option<u64> {
        match self {
            Self::Unestablished | Self::ResetPending => None,
            Self::Established(sequence) => Some(sequence),
        }
    }

    fn into_previous_state(self) -> RegistrySequencePreviousState {
        match self {
            Self::Unestablished => RegistrySequencePreviousState::Unestablished,
            Self::ResetPending => RegistrySequencePreviousState::ResetPending,
            Self::Established(sequence) => RegistrySequencePreviousState::Established(sequence),
        }
    }
}

impl RegistryLock {
    pub fn resolved_hostname(&self) -> &str {
        self.resolved_hostname.as_str()
    }

    pub fn yanked_versions(&self) -> &YankedRegistryVersions {
        &self.yanked_versions
    }
}

/// The full carina-providers.lock file.
///
/// `LockFile` deliberately implements neither `Serialize` nor `Deserialize`.
/// Serialization is performed by [`GuardedLockFile::save`], while
/// deserialization is routed through [`Self::load`], which checks the format
/// version before the current schema can consume or rewrite the file.
#[derive(Debug, Clone)]
pub struct LockFile {
    version: u32,
    registry_host: BTreeMap<CanonicalRegistryHostname, RegistryHostLock>,
    pub provider: Vec<LockEntry<RegistryLock>>,
    egress: BTreeMap<EgressArtifactKey, crate::EgressLockRecord>,
    credentials: BTreeMap<EgressArtifactKey, crate::CredentialLockRecord>,
    unpinned_registry_ratchets: UnpinnedRegistryRatchets,
}

/// Identity of the lock entry that owns an egress record.
///
/// Remote provider sources can legitimately have multiple locked artifacts,
/// so the source alone is not an artifact identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct EgressArtifactKey {
    source: String,
    sha256: String,
}

impl EgressArtifactKey {
    fn from_entry(entry: &LockEntry<RegistryLock>) -> Self {
        Self {
            source: entry.source(),
            sha256: entry.sha256.clone(),
        }
    }
}

/// The crate-internal serialization view of [`LockFile`]. Field order and
/// omission rules are part of the lock-file byte format and must stay aligned
/// with the former direct `LockFile` serialization.
#[derive(Serialize)]
struct SerializableLockFile<'a> {
    version: &'a u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    registry_host: &'a BTreeMap<CanonicalRegistryHostname, RegistryHostLock>,
    provider: Vec<SerializableCurrentProviderEntry<'a>>,
    #[serde(default, skip_serializing_if = "UnpinnedRegistryRatchets::is_empty")]
    unpinned_registry_ratchets: &'a UnpinnedRegistryRatchets,
}

#[derive(Serialize)]
struct SerializableCurrentProviderEntry<'a> {
    #[serde(flatten)]
    entry: &'a LockEntry<RegistryLock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    egress: Option<&'a crate::EgressLockRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    credentials: Option<&'a crate::CredentialLockRecord>,
}

mod registry_lock_with_host {
    use super::*;

    /// A provider registry record paired with the host pin it references. This
    /// is the only result of converting verified discovery into persisted state.
    pub(super) struct RegistryLockWithHost {
        host: (CanonicalRegistryHostname, RegistryHostLock),
        registry: RegistryLock,
        sequence_notice: Option<RegistrySequenceNotice>,
    }

    impl RegistryLock {
        pub(super) fn from_resolved_registry(
            registry: ResolvedRegistry,
            ratchets: RegistryRatchets,
            validated_sequence: ValidatedRegistrySequence,
            source_key: &RemoteSourceKey,
        ) -> RegistryLockWithHost {
            let ResolvedRegistry {
                hostname,
                discovery_pin,
            } = registry;
            let RegistryRatchets {
                sequence,
                valid_until_present,
                yanked_versions,
                signature,
                transparency_log_present,
            } = ratchets;
            let (sequence_anchor, sequence_notice) =
                validated_sequence.into_anchor_and_notice(source_key);
            let hostname = CanonicalRegistryHostname::from(hostname);
            RegistryLockWithHost {
                host: (hostname.clone(), RegistryHostLock::pinned(discovery_pin)),
                registry: Self {
                    resolved_hostname: hostname,
                    sequence,
                    sequence_anchor,
                    valid_until_present,
                    yanked_versions,
                    signature,
                    transparency_log_present,
                },
                sequence_notice,
            }
        }
    }

    impl GuardedLockFile<'_> {
        /// Insert a registry provider together with its host record and the
        /// notice released by the guarded lock's next successful save.
        pub(super) fn upsert_registry_with_host(
            &mut self,
            entry: LockEntry<NoRegistryLock>,
            registry_with_host: RegistryLockWithHost,
        ) {
            let RegistryLockWithHost {
                host: (hostname, host),
                registry,
                sequence_notice,
            } = registry_with_host;
            self.registry_host.insert(hostname, host);

            let mut entry = entry.into_stored();
            entry.registry = Some(registry);
            self.upsert_entry(entry);
            self.queue_registry_sequence_notice(sequence_notice);
        }
    }
}

/// A validated identity re-pin that has not mutated its lock file yet.
/// The exclusive borrow keeps the previewed state unchanged until this value
/// is either consumed by [`Self::commit`] or dropped.
pub struct PreparedRegistryIdentityRepin<'a> {
    lock_file: &'a mut LockFile,
    source_key: String,
    target: RegistryRecoveryTarget<RegistryIdentityRepinState>,
}

/// A validated registry re-bootstrap that has not mutated its lock file yet.
/// The exclusive borrow keeps the previewed state unchanged until this value
/// is either consumed by [`Self::commit`] or dropped.
pub struct PreparedRegistryRebootstrap<'a> {
    lock_file: &'a mut LockFile,
    source_key: String,
    target: RegistryRecoveryTarget<RegistryRebootstrapState>,
}

/// A validated host discovery re-pin that holds the one resolved host record
/// used by commit and the concrete values it will discard.
pub struct PreparedRegistryDiscoveryRepin<'a> {
    host: &'a mut RegistryHostLock,
    hostname: String,
    discarded: PreparedRegistryDiscoveryRepinState,
}

enum PreparedRegistryDiscoveryRepinState {
    Pinned {
        discarded: RegistryDiscoveryPin,
        retained: UnconsumedDiscoveryValues,
    },
    MigrationPending(LegacyRegistryDiscoveryPins),
}

#[derive(Deserialize)]
struct LockFileVersion {
    version: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedLockFile {
    #[serde(rename = "version")]
    _version: u32,
    #[serde(default)]
    registry_host: BTreeMap<String, RegistryHostLock>,
    #[serde(default)]
    provider: Vec<CurrentProviderEntry>,
    #[serde(default)]
    unpinned_registry_ratchets: UnpinnedRegistryRatchets,
}

/// Source and pin are decoded together: registry version pins cannot represent
/// a GitHub artifact, and GitHub pins always contain an exact artifact ID.
#[derive(Deserialize)]
struct CurrentProviderEntry {
    name: String,
    #[serde(flatten, deserialize_with = "CurrentProviderPin::deserialize")]
    pin: LockEntryKind,
    sha256: String,
    #[serde(default)]
    registry: Option<RegistryLock>,
    #[serde(default)]
    egress: Option<crate::EgressLockRecord>,
    #[serde(default)]
    credentials: Option<crate::CredentialLockRecord>,
}

fn decode_registry_source<'de, D>(deserializer: D) -> Result<RegistrySource, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match ProviderSource::deserialize(deserializer)? {
        ProviderSource::Remote(RemoteSource::Registry(source)) => Ok(source),
        _ => Err(serde::de::Error::custom(
            "registry pin requires a registry source",
        )),
    }
}

fn decode_github_source<'de, D>(deserializer: D) -> Result<GithubSource, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match ProviderSource::deserialize(deserializer)? {
        ProviderSource::Remote(RemoteSource::GithubDirect(source)) => Ok(source),
        _ => Err(serde::de::Error::custom(
            "GitHub pin requires a GitHub source",
        )),
    }
}

fn decode_file_source<'de, D>(deserializer: D) -> Result<FileSource, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match ProviderSource::deserialize(deserializer)? {
        ProviderSource::File(source) => Ok(source),
        _ => Err(serde::de::Error::custom("file pin requires a file source")),
    }
}

impl CurrentProviderEntry {
    fn into_entry(
        self,
    ) -> (
        LockEntry<RegistryLock>,
        Option<crate::EgressLockRecord>,
        Option<crate::CredentialLockRecord>,
    ) {
        (
            LockEntry {
                name: self.name,
                kind: self.pin,
                sha256: self.sha256,
                registry: self.registry,
            },
            self.egress,
            self.credentials,
        )
    }
}

fn canonicalize_registry_host_keys<T>(
    registry_host: BTreeMap<String, T>,
    path: &Path,
) -> Result<BTreeMap<CanonicalRegistryHostname, T>, LockFileError> {
    let mut canonical = BTreeMap::new();
    for (hostname, host) in registry_host {
        let hostname = CanonicalRegistryHostname::from(hostname);
        if canonical.insert(hostname.clone(), host).is_some() {
            return Err(LockFileError::RegistryHostKeyConflict {
                path: path.to_path_buf(),
                hostname: hostname.to_string(),
            });
        }
    }
    Ok(canonical)
}

fn parse_lock_toml<T>(content: &str, path: &Path) -> Result<T, LockFileError>
where
    T: DeserializeOwned,
{
    toml::from_str(content).map_err(|source| LockFileError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

/// Keep the complete error variant set and its rendered-message samples in one
/// declaration. Adding a variant cannot compile until it also supplies the
/// sample scanned by `lock_file_error_messages_never_instruct_wholesale_deletion`.
macro_rules! define_lock_file_error {
    ($($variant:ident $fields:tt => $sample:expr),+ $(,)?) => {
        #[derive(Debug)]
        pub enum LockFileError {
            $($variant $fields,)+
        }

        #[cfg(test)]
        impl LockFileError {
            fn display_test_samples() -> Vec<(&'static str, Self)> {
                vec![$((stringify!($variant), $sample),)+]
            }
        }
    };
}

define_lock_file_error! {
    Read {
        path: PathBuf,
        source: io::Error,
    } => Self::Read {
        path: PathBuf::from("carina-providers.lock"),
        source: io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
    },
    MissingVersion {
        path: PathBuf,
    } => Self::MissingVersion {
        path: PathBuf::from("carina-providers.lock"),
    },
    VersionTooNew {
        found: u32,
        supported: u32,
    } => Self::VersionTooNew {
        found: LockFile::CURRENT_VERSION + 1,
        supported: LockFile::CURRENT_VERSION,
    },
    UnsupportedVersion {
        path: PathBuf,
        project_dir: PathBuf,
        found: u32,
        supported: u32,
    } => Self::UnsupportedVersion {
        path: PathBuf::from("project/carina-providers.lock"),
        project_dir: PathBuf::from("project"),
        found: 4,
        supported: LockFile::CURRENT_VERSION,
    },
    InvalidVersion {
        found: u32,
    } => Self::InvalidVersion {
        found: 0,
    },
    MissingRegistryHostRecord {
        project_dir: PathBuf,
        provider: String,
        hostname: String,
    } => Self::MissingRegistryHostRecord {
        project_dir: PathBuf::from("."),
        provider: "example/provider".into(),
        hostname: "registry.carina-rs.dev".into(),
    },
    RegistryHostKeyConflict {
        path: PathBuf,
        hostname: String,
    } => Self::RegistryHostKeyConflict {
        path: PathBuf::from("carina-providers.lock"),
        hostname: "registry.carina-rs.dev".into(),
    },
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    } => {
        let source = match toml::from_str::<LockFileVersion>("version = [") {
            Ok(_) => panic!("malformed TOML unexpectedly parsed"),
            Err(error) => error,
        };
        Self::Parse {
            path: PathBuf::from("carina-providers.lock"),
            source,
        }
    },
    InvalidGithubReleasePin {
        path: PathBuf,
        source: String,
        version: String,
        tag: ReleaseTag,
    } => Self::InvalidGithubReleasePin {
        path: PathBuf::from("carina-providers.lock"),
        source: "github.com/acme/widget".into(),
        version: "1.0.0".into(),
        tag: ReleaseTag::from_lock("v2.0.0".into()),
    },
    RegistryIdentityPinConflict {
        path: PathBuf,
        provider: String,
        source: Box<RegistryIdentityPinConflict>,
    } => Self::RegistryIdentityPinConflict {
        path: PathBuf::from("carina-providers.lock"),
        provider: "example/provider".into(),
        source: Box::new(RegistryIdentityPinConflict {
            left: Box::new(CurrentSignerPins {
                source: SourcePin {
                    oidc_issuer: "issuer-a".into(),
                    repository_owner_id: "owner".into(),
                    repository_id: "identity-a".into(),
                },
                workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
            }),
            right: Box::new(CurrentSignerPins {
                source: SourcePin {
                    oidc_issuer: "issuer-b".into(),
                    repository_owner_id: "owner".into(),
                    repository_id: "identity-b".into(),
                },
                workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
            }),
        }),
    },
}

impl fmt::Display for LockFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(f, "Failed to read {}: {source}", path.display())
            }
            Self::MissingVersion { path } => write!(
                f,
                "Lock file {} has no format version and predates lock format versioning. It cannot be distinguished from a lock whose protection fields were stripped by an older Carina binary. Because automatic migration is unsafe, restore this file from version control or backup so its recorded protection state remains intact; if no trustworthy copy exists, preserve it for manual inspection and make any decision to move it aside explicitly.",
                path.display()
            ),
            Self::InvalidGithubReleasePin {
                path,
                source,
                version,
                tag,
            } => write!(
                f,
                "Malformed GitHub release entry for '{source}' in {}: version '{version}' does not match tag '{tag}'",
                path.display()
            ),
            Self::VersionTooNew { found, supported } => write!(
                f,
                "Lock file version {found} is newer than supported version {supported}. Please upgrade Carina."
            ),
            Self::UnsupportedVersion {
                path,
                project_dir,
                found,
                supported,
            } => {
                let init = ProjectCommand::new("init", project_dir);
                write!(
                    f,
                    "Lock file {} uses format version {found}, but this Carina reads only version {supported}. ",
                    path.display()
                )?;
                if *found == 5 {
                    write!(
                        f,
                        "Carina v0.21.0 is the last release that reads format 5. Run `{init}` with Carina v0.21.0 to rewrite it as format 6, then upgrade. If the project declares no provider to install, v0.21.0 leaves the file unchanged. In that case, if the file contains nothing but its `version` line, delete it; `{init}` writes a new one once the project declares a provider to install. Otherwise keep its records: declare one provider temporarily, run `{init}` with Carina v0.21.0, then remove the declaration. The temporary provider's entry stays in the lock file."
                    )
                } else {
                    write!(
                        f,
                        "Rewrite it with Carina v0.15.0, the last release that converts older lock formats: run `{init}` with v0.15.0, and if it reports a required recovery command (such as `providers repin-discovery` or `providers repin-identity`), run that first, then `{init}` again. This writes format 5; then run `{init}` with Carina v0.21.0 to rewrite the lock as format 6, since this Carina no longer reads format 5."
                    )
                }
            }
            Self::InvalidVersion { found } => write!(
                f,
                "Lock file version {found} is not a valid lock format. Restore a valid lock from version control or backup, or preserve this file for manual recovery."
            ),
            Self::MissingRegistryHostRecord {
                project_dir,
                provider,
                hostname,
            } => {
                let path = provider_lock_path(project_dir);
                write!(
                    f,
                    "Lock file {} records registry provider {provider:?} as resolved through host {hostname:?}, but that host record is missing. The host record must be restored before a normal `{}` can re-resolve against that host and re-establish the discovery pin.",
                    path.display(),
                    ProjectCommand::new("init", project_dir)
                )
            }
            Self::RegistryHostKeyConflict { path, hostname } => write!(
                f,
                "Lock file {} contains multiple registry host records that canonicalize to {hostname:?}. Loading cannot choose between their security states; reconcile those host records in place without discarding protection state, or restore the file from version control or backup.",
                path.display()
            ),
            Self::Parse { path, source } => write!(
                f,
                "Failed to parse {}: {source}\nhint: correct the reported malformed record in place, preserving every other provider and registry protection record; otherwise restore the file from version control or backup.",
                path.display()
            ),
            Self::RegistryIdentityPinConflict {
                path,
                provider,
                source,
            } => write!(
                f,
                "Lock file {} contains {source} in records for registry provider {provider:?}; correct those provider records in place so their identity pins agree, preserving all other provider and registry protection records; otherwise restore the file from version control or backup.",
                path.display(),
            ),
        }
    }
}

impl std::error::Error for LockFileError {}

#[derive(Debug)]
pub enum LockConstraintError {
    LockFile(LockFileError),
    ConstraintMismatch {
        provider: String,
        locked_version: String,
        constraint: String,
        project_dir: PathBuf,
    },
}

impl fmt::Display for LockConstraintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockFile(error) => error.fmt(f),
            Self::ConstraintMismatch {
                provider,
                locked_version,
                constraint,
                project_dir,
            } => write!(
                f,
                "Provider '{provider}' locked at version {locked_version}, but constraint '{constraint}' requires a different version.\nRun `{}` to resolve.",
                ProjectCommand::new("init --upgrade", project_dir)
            ),
        }
    }
}

impl std::error::Error for LockConstraintError {}

impl From<LockFileError> for LockConstraintError {
    fn from(error: LockFileError) -> Self {
        Self::LockFile(error)
    }
}

impl Default for LockFile {
    fn default() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            registry_host: BTreeMap::new(),
            provider: Vec::new(),
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        }
    }
}

impl<'a> PreparedRegistryIdentityRepin<'a> {
    /// Return the identity pin that committing this recovery will discard.
    pub fn identity_pin(&self) -> &CurrentSignerPins {
        &self.target.state().pin
    }

    /// Consume this prepared recovery and clear its previewed identity pin.
    pub fn commit(self) -> Result<(), RegistryLockRecoveryError> {
        let Self {
            lock_file,
            source_key,
            target,
        } = self;
        lock_file.commit_prepared_registry_identity_repin(source_key, target)
    }
}

impl PreparedRegistryRebootstrap<'_> {
    /// Return the observation and anchor that committing this recovery will discard.
    pub fn freshness(&self) -> RegistryFreshness {
        RegistryFreshness {
            sequence: self.target.state().sequence.value(),
            sequence_anchor: self
                .target
                .sequence_anchor()
                .and_then(RegistrySequenceAnchor::value),
        }
    }

    /// Consume this prepared recovery and clear its previewed freshness pair.
    pub fn commit(self) -> Result<(), RegistryLockRecoveryError> {
        let Self {
            lock_file,
            source_key,
            target,
        } = self;
        lock_file.commit_prepared_registry_rebootstrap(source_key, target)
    }
}

impl fmt::Display for PreparedRegistryDiscoveryRepin<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Registry host: {}", self.hostname)?;
        match &self.discarded {
            PreparedRegistryDiscoveryRepinState::Pinned { discarded, .. } => {
                for (field, value) in discarded.values() {
                    writeln!(f, "Discarding pinned discovery value {field}: {value}")?;
                }
            }
            PreparedRegistryDiscoveryRepinState::MigrationPending(pins) => {
                for pin in pins.iter() {
                    writeln!(
                        f,
                        "Discarding migrated legacy discovery API base: {}",
                        pin.api_base_url
                    )?;
                    writeln!(
                        f,
                        "Discarding migrated legacy discovery document SHA-256: {}",
                        pin.discovery_sha256
                    )?;
                }
            }
        }
        write!(
            f,
            "All provider entries and provider security state will be retained."
        )
    }
}

impl PreparedRegistryDiscoveryRepin<'_> {
    /// Clear the consumed values without touching provider-owned state or
    /// pinned discovery values this client does not consume.
    pub fn commit(self) {
        let Self {
            host, discarded, ..
        } = self;
        let retained = match discarded {
            PreparedRegistryDiscoveryRepinState::Pinned { retained, .. } => retained,
            PreparedRegistryDiscoveryRepinState::MigrationPending(_) => {
                UnconsumedDiscoveryValues::default()
            }
        };
        host.discovery = RegistryDiscoveryPinState::Unpinned(retained);
    }
}

#[cfg(test)]
pub(crate) fn resolve_parent(path: &Path) -> &Path {
    // Empty parents (bare relative filenames) and paths with no parent (such as
    // roots) both fall back to the current directory. For bare filenames, this
    // keeps the temporary file on the target's mount.
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

#[cfg(test)]
type LockFileRenameHook =
    Box<dyn FnOnce(&mut carina_core::paths::StagedFile, &ResolvedPath) -> io::Result<()>>;

#[cfg(test)]
std::thread_local! {
    static LOCK_FILE_RENAME_HOOK: std::cell::RefCell<Option<LockFileRenameHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn replace_lock_file_for_test(
    staged: &mut carina_core::paths::StagedFile,
    target: &ResolvedPath,
) -> Option<io::Result<()>> {
    LOCK_FILE_RENAME_HOOK
        .with(|hook| hook.borrow_mut().take())
        .map(|replace| replace(staged, target))
}

impl LockFile {
    /// The only supported format, used for both reads and writes.
    pub const CURRENT_VERSION: u32 = 6;

    fn registry_host_lock(&self, hostname: &str) -> Option<&RegistryHostLock> {
        self.registry_host.get(hostname)
    }

    fn sources_match(existing: &str, requested: &str) -> bool {
        existing == requested || canonical_lock_source(existing) == canonical_lock_source(requested)
    }

    /// Load `carina-providers.lock`.
    ///
    /// Returns `Ok(None)` when the file is absent (normal first-run case).
    /// Parse errors — including an entry that can't be discriminated into a
    /// [`LockEntryKind`] variant — surface as `Err` rather than being silently
    /// collapsed into a default-empty lock.
    ///
    /// `project_dir` is also the user-facing project argument used in
    /// remediation commands; callers must not derive it from a canonicalized
    /// lock path.
    pub fn load(project_dir: &ResolvedPath) -> Result<Option<LockFile>, LockFileError> {
        let project = project_dir.clone();
        let path = project
            .join(PROVIDER_LOCK_FILE_NAME)
            .map_err(|source| LockFileError::Read {
                path: project_dir.source_label().join(PROVIDER_LOCK_FILE_NAME),
                source,
            })?;
        let Some(content) = Self::read_from_path(&path)? else {
            return Ok(None);
        };
        Self::parse_toml_str(&content, &path.source_label(), project_dir).map(Some)
    }

    fn read_from_path(path: &ResolvedPath) -> Result<Option<String>, LockFileError> {
        match path.read_to_string() {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(LockFileError::Read {
                path: path.source_label(),
                source,
            }),
        }
    }

    #[cfg(test)]
    fn load_from_path(path: &Path) -> Result<Option<LockFile>, LockFileError> {
        let Some(content) = Self::read_from_path(&ResolvedPath::new(path).map_err(|source| {
            LockFileError::Read {
                path: path.to_path_buf(),
                source,
            }
        })?)?
        else {
            return Ok(None);
        };
        Self::parse_toml_str(
            &content,
            path,
            &ResolvedPath::new(resolve_parent(path)).map_err(|source| LockFileError::Read {
                path: path.to_path_buf(),
                source,
            })?,
        )
        .map(Some)
    }

    /// Reject unsupported versions before decoding any provider records.
    fn parse_toml_str(
        content: &str,
        path: &Path,
        project_dir: &ResolvedPath,
    ) -> Result<LockFile, LockFileError> {
        let header: LockFileVersion = parse_lock_toml(content, path)?;
        let version = header
            .version
            .ok_or_else(|| LockFileError::MissingVersion {
                path: path.to_path_buf(),
            })?;
        match version {
            Self::CURRENT_VERSION => {
                let unchecked: UncheckedLockFile = parse_lock_toml(content, path)?;
                Self::from_unchecked(unchecked, path, project_dir)
            }
            1..Self::CURRENT_VERSION => Err(LockFileError::UnsupportedVersion {
                path: path.to_path_buf(),
                project_dir: project_dir.source_label(),
                found: version,
                supported: Self::CURRENT_VERSION,
            }),
            found if found > Self::CURRENT_VERSION => Err(LockFileError::VersionTooNew {
                found,
                supported: Self::CURRENT_VERSION,
            }),
            found => Err(LockFileError::InvalidVersion { found }),
        }
    }

    #[cfg(test)]
    fn from_toml_str(content: &str, path: &Path) -> Result<Self, LockFileError> {
        Self::parse_toml_str(
            content,
            path,
            &ResolvedPath::new(resolve_parent(path)).unwrap(),
        )
    }

    fn from_unchecked(
        unchecked: UncheckedLockFile,
        path: &Path,
        project_dir: &ResolvedPath,
    ) -> Result<Self, LockFileError> {
        let UncheckedLockFile {
            _version: _,
            registry_host,
            provider,
            unpinned_registry_ratchets,
        } = unchecked;
        let registry_host = canonicalize_registry_host_keys(registry_host, path)?;
        let mut egress = BTreeMap::new();
        let mut credentials = BTreeMap::new();
        let provider = provider
            .into_iter()
            .map(|current| {
                let (entry, record, credential_record) = current.into_entry();
                if let Some(record) = credential_record {
                    credentials.insert(EgressArtifactKey::from_entry(&entry), record);
                }
                if let Some(record) = record {
                    egress.insert(EgressArtifactKey::from_entry(&entry), record);
                }
                entry
            })
            .collect();
        let mut lock = Self::from_parts(
            registry_host,
            provider,
            egress,
            unpinned_registry_ratchets,
            path,
            project_dir,
        )?;
        lock.credentials = credentials;
        Ok(lock)
    }

    fn from_parts(
        registry_host: BTreeMap<CanonicalRegistryHostname, RegistryHostLock>,
        provider: Vec<LockEntry<RegistryLock>>,
        egress: BTreeMap<EgressArtifactKey, crate::EgressLockRecord>,
        unpinned_registry_ratchets: UnpinnedRegistryRatchets,
        path: &Path,
        project_dir: &ResolvedPath,
    ) -> Result<Self, LockFileError> {
        let unpinned_registry_ratchets =
            unpinned_registry_ratchets
                .into_canonical()
                .map_err(|conflict| LockFileError::RegistryIdentityPinConflict {
                    path: path.to_path_buf(),
                    provider: conflict.provider,
                    source: Box::new(conflict.source),
                })?;
        for entry in &provider {
            match &entry.kind {
                LockEntryKind::GithubRelease {
                    source: _,
                    version,
                    tag,
                    asset_id: _,
                    constraint: _,
                } => {
                    let version_matches_tag = tag
                        .semver()
                        .is_some_and(|tag_version| version == &tag_version);
                    if !version_matches_tag {
                        return Err(LockFileError::InvalidGithubReleasePin {
                            path: path.to_path_buf(),
                            source: entry.source(),
                            version: version.to_string(),
                            tag: tag.clone(),
                        });
                    }
                }
                LockEntryKind::Version {
                    source: _,
                    version: _,
                    constraint: _,
                }
                | LockEntryKind::Revision {
                    source: _,
                    revision: _,
                    resolved_sha: _,
                    artifact_id: _,
                }
                | LockEntryKind::RegistryRevision {
                    source: _,
                    revision: _,
                    version: _,
                }
                | LockEntryKind::File { .. } => {}
            }
        }
        for entry in &provider {
            let Some(registry) = &entry.registry else {
                continue;
            };
            if !registry_host.contains_key(registry.resolved_hostname()) {
                return Err(LockFileError::MissingRegistryHostRecord {
                    project_dir: project_dir.source_label(),
                    provider: entry.source(),
                    hostname: registry.resolved_hostname().to_owned(),
                });
            }
        }
        let mut lock = Self {
            version: Self::CURRENT_VERSION,
            registry_host,
            provider,
            egress,
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets,
        };
        lock.attach_unpinned_registry_ratchets()
            .map_err(|conflict| LockFileError::RegistryIdentityPinConflict {
                path: path.to_path_buf(),
                provider: conflict.provider,
                source: Box::new(conflict.source),
            })?;
        Ok(lock)
    }

    pub(crate) fn to_toml_string(&self) -> Result<String, toml::ser::Error> {
        let provider = self
            .provider
            .iter()
            .map(|entry| SerializableCurrentProviderEntry {
                entry,
                egress: self.egress.get(&EgressArtifactKey::from_entry(entry)),
                credentials: self.credentials.get(&EgressArtifactKey::from_entry(entry)),
            })
            .collect();
        toml::to_string_pretty(&SerializableLockFile {
            version: &self.version,
            registry_host: &self.registry_host,
            provider,
            unpinned_registry_ratchets: &self.unpinned_registry_ratchets,
        })
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::install_lock::save_lock_file_fixture(self, path)
    }

    /// Find an entry matching `(source, version)` for modes with a published
    /// version pin. Git revision and file entries never match.
    fn find(&self, source: &str, version: &str) -> Option<&LockEntry<RegistryLock>> {
        self.provider.iter().find(|e| {
            Self::sources_match(&e.source(), source)
                && e.kind.resolved_version().as_deref() == Some(version)
        })
    }

    /// Find a version pin selected by a validated remote provider source.
    pub fn find_by_source_key_and_version(
        &self,
        source: &RemoteSourceKey,
        version: &str,
    ) -> Option<&LockEntry<RegistryLock>> {
        self.find(source.as_str(), version)
    }

    fn find_by_source(&self, source: &str) -> Option<&LockEntry<RegistryLock>> {
        self.provider
            .iter()
            .find(|e| Self::sources_match(&e.source(), source))
    }

    fn find_by_remote_config(
        &self,
        config: &ProviderLoadingConfig,
        source: &RemoteSource,
    ) -> Option<&LockEntry<RegistryLock>> {
        let source_key = source.source_key();
        self.provider.iter().find(|entry| {
            Self::sources_match(&entry.source(), source_key.as_str())
                && lock_entry_matches_remote_config(entry, config)
        })
    }

    /// Return the egress record owned by the lock entry for this exact
    /// verified declaration's canonical source.
    pub fn locked_egress(
        &self,
        declaration: &crate::VerifiedEgressDeclaration,
        project_dir: &ResolvedPath,
    ) -> Option<crate::LockedEgress> {
        self.locked_egress_for_artifact(
            declaration.source(),
            declaration.sha256().as_str(),
            project_dir,
        )
    }

    pub fn locked_credentials(
        &self,
        declaration: &crate::VerifiedCredentialDeclaration,
        project: &ResolvedPath,
    ) -> Option<crate::LockedCredentials> {
        crate::LockedCredentials::for_artifact(self, declaration, project)
    }

    pub(crate) fn credential_record_for_artifact(
        &self,
        declaration: &crate::VerifiedCredentialDeclaration,
        project: &ResolvedPath,
    ) -> Option<(&LockEntry<RegistryLock>, &crate::CredentialLockRecord)> {
        let entry = self.find_by_verified_artifact(
            declaration.source(),
            declaration.sha256().as_str(),
            project,
        )?;
        let record = self
            .credentials
            .get(&EgressArtifactKey::from_entry(entry))?;
        Some((entry, record))
    }

    fn credential_record_for_display(
        &self,
        source: &crate::CanonicalSource,
        project: &ResolvedPath,
    ) -> Option<&crate::CredentialLockRecord> {
        self.provider.iter().find_map(|entry| {
            let locked_source =
                crate::CanonicalSource::from_provider_source(entry.kind.source(), project)?;
            if &locked_source != source {
                return None;
            }
            self.credentials.get(&EgressArtifactKey::from_entry(entry))
        })
    }

    fn record_credentials(
        &mut self,
        names: &crate::ConsentedCredentialNames,
        project: &ResolvedPath,
    ) -> Result<(), crate::CredentialConsentError> {
        let declaration = names.declaration();
        let entry = self
            .find_by_verified_artifact(declaration.source(), declaration.sha256().as_str(), project)
            .ok_or(crate::CredentialConsentError::DeclarationMismatch)?;
        let key = EgressArtifactKey::from_entry(entry);
        if declaration.attributes().is_empty() {
            self.credentials.remove(&key);
        } else {
            self.credentials.insert(key, names.lock_record());
        }
        Ok(())
    }

    fn locked_egress_for_artifact(
        &self,
        source: &crate::CanonicalSource,
        sha256: &str,
        project_dir: &ResolvedPath,
    ) -> Option<crate::LockedEgress> {
        let entry = self.find_by_verified_artifact(source, sha256, project_dir)?;
        let locked_source =
            crate::CanonicalSource::from_provider_source(entry.kind.source(), project_dir)?;
        let record = self
            .egress
            .get(&EgressArtifactKey::from_entry(entry))?
            .clone();
        Some(crate::LockedEgress::new(
            locked_source,
            crate::Sha256::from_lock(entry.sha256.clone()),
            record,
            project_dir,
        ))
    }

    fn find_by_verified_artifact(
        &self,
        source: &crate::CanonicalSource,
        sha256: &str,
        project_dir: &ResolvedPath,
    ) -> Option<&LockEntry<RegistryLock>> {
        self.provider.iter().find(|entry| {
            let source_matches =
                crate::CanonicalSource::from_provider_source(entry.kind.source(), project_dir)
                    .as_ref()
                    == Some(source);
            source_matches && (source.is_file() || entry.sha256 == sha256)
        })
    }

    fn egress_record_for_display(
        &self,
        source: &crate::CanonicalSource,
        project_dir: &ResolvedPath,
    ) -> Option<&crate::EgressLockRecord> {
        self.provider.iter().find_map(|entry| {
            let locked_source =
                crate::CanonicalSource::from_provider_source(entry.kind.source(), project_dir)?;
            if &locked_source != source {
                return None;
            }
            self.egress.get(&EgressArtifactKey::from_entry(entry))
        })
    }

    fn explicit_egress_for_carry_over(
        &self,
        declaration: &crate::VerifiedEgressDeclaration,
        project_dir: &ResolvedPath,
    ) -> Option<crate::LockedEgress> {
        self.provider.iter().find_map(|entry| {
            let locked_source =
                crate::CanonicalSource::from_provider_source(entry.kind.source(), project_dir)?;
            if &locked_source != declaration.source() {
                return None;
            }
            let record = self.egress.get(&EgressArtifactKey::from_entry(entry))?;
            if record.hosts()? != declaration.patterns() {
                return None;
            }
            let locked = crate::LockedEgress::new(
                locked_source,
                crate::Sha256::from_lock(entry.sha256.clone()),
                record.clone(),
                project_dir,
            );
            locked.explicit_consent().is_some().then_some(locked)
        })
    }

    fn record_egress_consent(
        &mut self,
        declaration: &crate::VerifiedEgressDeclaration,
        consent: crate::EgressConsent,
        project_dir: &ResolvedPath,
    ) -> Result<(), crate::EgressConsentError> {
        crate::ConsentedEgress::from_consent(declaration.clone(), consent.clone())?;
        let record = match consent {
            crate::EgressConsent::CarinaRsSigned(_) => {
                crate::EgressLockRecord::carina_rs_signed(declaration.patterns().clone())
            }
            crate::EgressConsent::Explicit(_) => {
                crate::EgressLockRecord::explicit(declaration.patterns().clone())
            }
        };
        let entry = self
            .find_by_verified_artifact(
                declaration.source(),
                declaration.sha256().as_str(),
                project_dir,
            )
            .ok_or(crate::EgressConsentError::MissingLockEntry)?;
        let artifact_key = EgressArtifactKey::from_entry(entry);
        self.egress.insert(artifact_key, record);
        Ok(())
    }

    fn clear_empty_egress_declaration(
        &mut self,
        declaration: crate::VerifiedEgressDeclaration,
        project_dir: &ResolvedPath,
    ) -> Result<(), crate::EgressConsentError> {
        crate::ConsentedEgress::nothing_declared(declaration.clone())?;
        let entry = self
            .find_by_verified_artifact(
                declaration.source(),
                declaration.sha256().as_str(),
                project_dir,
            )
            .ok_or(crate::EgressConsentError::MissingLockEntry)?;
        let artifact_key = EgressArtifactKey::from_entry(entry);
        self.egress.remove(&artifact_key);
        Ok(())
    }

    fn find_registry_by_source_with_index(&self, source: &str) -> Option<(usize, &RegistryLock)> {
        self.provider.iter().enumerate().find_map(|(index, entry)| {
            Self::sources_match(&entry.source(), source)
                .then_some(entry.registry.as_ref())
                .flatten()
                .map(|registry| (index, registry))
        })
    }

    fn find_registry_by_source(&self, source: &str) -> Option<&RegistryLock> {
        self.find_registry_by_source_with_index(source)
            .map(|(_, registry)| registry)
    }

    /// Find a lock entry selected by a validated remote provider source.
    pub fn find_by_source_key(&self, source: &RemoteSourceKey) -> Option<&LockEntry<RegistryLock>> {
        self.find_by_source(source.as_str())
    }

    fn resolve_registry_recovery(
        &self,
        provider: &str,
    ) -> Result<ResolvedRegistryRecovery, RegistryLockRecoveryError> {
        let source = provider.parse::<ProviderSource>().map_err(|reason| {
            RegistryLockRecoveryError::InvalidProvider {
                provider: provider.to_string(),
                reason: reason.to_string(),
            }
        })?;
        let source_key = match source {
            ProviderSource::Remote(RemoteSource::Registry(source)) => {
                source.source_key().to_string()
            }
            ProviderSource::File(_) | ProviderSource::Remote(RemoteSource::GithubDirect(_)) => {
                return Err(RegistryLockRecoveryError::NotRegistryProvider {
                    provider: provider.to_string(),
                });
            }
        };
        if let Some((index, registry)) = self.find_registry_by_source_with_index(&source_key) {
            let recorded = RegistryRatchets::from(registry);
            let state = match self.unpinned_registry_ratchets.get(&source_key) {
                Some(unpinned) => recorded
                    .merge(unpinned)
                    .map_err(RegistryLockRecoveryError::IdentityPinConflict)?,
                None => recorded,
            };
            return Ok(ResolvedRegistryRecovery {
                source_key,
                target: RegistryRecoveryTarget::Pinned {
                    index,
                    sequence_anchor: registry.sequence_anchor,
                    state,
                },
            });
        }
        let state = self
            .unpinned_registry_ratchets
            .get(&source_key)
            .cloned()
            .ok_or_else(|| RegistryLockRecoveryError::ProviderStateNotFound {
                provider: source_key.clone(),
            })?;
        Ok(ResolvedRegistryRecovery {
            source_key,
            target: RegistryRecoveryTarget::Unpinned { state },
        })
    }

    fn commit_prepared_registry_identity_repin(
        &mut self,
        source_key: String,
        target: RegistryRecoveryTarget<RegistryIdentityRepinState>,
    ) -> Result<(), RegistryLockRecoveryError> {
        match target {
            RegistryRecoveryTarget::Pinned { index, state, .. } => {
                let registry = self
                    .provider
                    .get_mut(index)
                    .and_then(|entry| entry.registry.as_mut())
                    .ok_or_else(|| RegistryLockRecoveryError::ProviderStateNotFound {
                        provider: source_key.clone(),
                    })?;
                state.residual.apply_to_registry(registry);
                self.unpinned_registry_ratchets.remove(&source_key);
            }
            RegistryRecoveryTarget::Unpinned { state } => {
                if !self
                    .unpinned_registry_ratchets
                    .commit_identity_repin(&source_key, state.residual)
                {
                    return Err(RegistryLockRecoveryError::ProviderStateNotFound {
                        provider: source_key,
                    });
                }
            }
        }
        Ok(())
    }

    fn commit_prepared_registry_rebootstrap(
        &mut self,
        source_key: String,
        target: RegistryRecoveryTarget<RegistryRebootstrapState>,
    ) -> Result<(), RegistryLockRecoveryError> {
        match target {
            RegistryRecoveryTarget::Pinned { index, state, .. } => {
                let registry = self
                    .provider
                    .get_mut(index)
                    .and_then(|entry| entry.registry.as_mut())
                    .ok_or_else(|| RegistryLockRecoveryError::ProviderStateNotFound {
                        provider: source_key.clone(),
                    })?;
                state.residual.apply_to_registry(registry);
                registry.sequence_anchor = RegistrySequenceAnchor::ResetPending;
                self.unpinned_registry_ratchets.remove(&source_key);
            }
            RegistryRecoveryTarget::Unpinned { state } => {
                if !self
                    .unpinned_registry_ratchets
                    .commit_rebootstrap(&source_key, state.residual)
                {
                    return Err(RegistryLockRecoveryError::ProviderStateNotFound {
                        provider: source_key,
                    });
                }
            }
        }
        Ok(())
    }

    /// Prepare an explicit identity re-pin without mutating the lock file.
    pub fn prepare_registry_identity_repin(
        &mut self,
        provider: &str,
    ) -> Result<PreparedRegistryIdentityRepin<'_>, RegistryLockRecoveryError> {
        let ResolvedRegistryRecovery { source_key, target } =
            self.resolve_registry_recovery(provider)?;
        let error_provider = source_key.clone();
        let target =
            target.try_map_state(|ratchets| ratchets.into_identity_repin_state(error_provider))?;
        Ok(PreparedRegistryIdentityRepin {
            lock_file: self,
            source_key,
            target,
        })
    }

    /// Prepare an explicit registry re-bootstrap without mutating the lock file.
    /// For a pinned provider, committing installs a persisted reset-pending
    /// anchor state that only a subsequent successful resolution consumes.
    /// Pre-pin observations have no anchor and remain first contact after their
    /// freshness observation is discarded.
    pub fn prepare_registry_rebootstrap(
        &mut self,
        provider: &str,
    ) -> Result<PreparedRegistryRebootstrap<'_>, RegistryLockRecoveryError> {
        let ResolvedRegistryRecovery { source_key, target } =
            self.resolve_registry_recovery(provider)?;
        let target = target.map_state(RegistryRatchets::into_rebootstrap_state);
        Ok(PreparedRegistryRebootstrap {
            lock_file: self,
            source_key,
            target,
        })
    }

    /// Prepare an explicit host discovery re-pin without mutating the lock.
    /// The returned exclusive borrow is the single lookup used for preview and
    /// commit, so the displayed host state cannot diverge from the write.
    pub fn prepare_registry_discovery_repin(
        &mut self,
        host: &str,
    ) -> Result<PreparedRegistryDiscoveryRepin<'_>, RegistryLockRecoveryError> {
        let hostname = CanonicalRegistryHostname::from(host);
        let host = hostname.as_str().to_owned();
        let Self { registry_host, .. } = self;
        let host_lock = registry_host.get_mut(hostname.as_str()).ok_or_else(|| {
            RegistryLockRecoveryError::RegistryHostStateNotFound { host: host.clone() }
        })?;
        let discarded = match &host_lock.discovery {
            RegistryDiscoveryPinState::Pinned(pin) => PreparedRegistryDiscoveryRepinState::Pinned {
                discarded: pin.consumed_values(),
                retained: pin.additional.clone(),
            },
            RegistryDiscoveryPinState::MigrationPendingAuthorization(pin) => {
                PreparedRegistryDiscoveryRepinState::MigrationPending(pin.clone())
            }
            RegistryDiscoveryPinState::Unpinned(_) => {
                return Err(RegistryLockRecoveryError::DiscoveryAlreadyUnpinned { host });
            }
        };
        Ok(PreparedRegistryDiscoveryRepin {
            host: host_lock,
            hostname: host,
            discarded,
        })
    }

    /// Find a revision-mode entry whose `resolved_sha` matches. Version and
    /// file entries can't have a resolved SHA, so they never match.
    fn find_by_source_and_sha(
        &self,
        source: &str,
        sha: &CommitSha,
    ) -> Option<&LockEntry<RegistryLock>> {
        self.provider.iter().find(|e| {
            Self::sources_match(&e.source(), source)
                && matches!(
                    &e.kind,
                    LockEntryKind::Revision { resolved_sha, .. } if resolved_sha == sha
                )
        })
    }

    /// Find a revision pin selected by a validated remote provider source.
    pub fn find_by_source_key_and_sha(
        &self,
        source: &RemoteSourceKey,
        sha: &CommitSha,
    ) -> Option<&LockEntry<RegistryLock>> {
        self.find_by_source_and_sha(source.as_str(), sha)
    }

    fn known_registry_ratchets(
        &self,
        source: &str,
    ) -> Result<RegistryRatchets, RegistryIdentityPinConflict> {
        let recorded = self
            .find_registry_by_source(source)
            .map(RegistryRatchets::from)
            .unwrap_or_default();
        let source_key = canonical_lock_source(source);
        match self.unpinned_registry_ratchets.get(&source_key) {
            Some(unpinned) => recorded.merge(unpinned),
            None => Ok(recorded),
        }
    }

    fn known_registry_ratchets_by_source_key(
        &self,
        source: &RemoteSourceKey,
    ) -> Result<RegistryRatchets, RegistryIdentityPinConflict> {
        self.known_registry_ratchets(source.as_str())
    }

    fn registry_sequence_previous_state(&self, source: &str) -> RegistrySequencePreviousState {
        self.find_registry_by_source(source)
            .map(|registry| registry.sequence_anchor)
            .map(RegistrySequenceAnchor::into_previous_state)
            .unwrap_or(RegistrySequencePreviousState::FirstContact)
    }

    fn registry_sequence_previous_state_by_source_key(
        &self,
        source: &RemoteSourceKey,
    ) -> RegistrySequencePreviousState {
        self.registry_sequence_previous_state(source.as_str())
    }

    #[cfg(test)]
    fn registry_sequence_anchor(&self, source: &str) -> Option<RegistrySequenceAnchor> {
        self.find_registry_by_source(source)
            .map(|registry| registry.sequence_anchor)
    }

    fn attach_unpinned_registry_ratchets(
        &mut self,
    ) -> Result<(), RegistryIdentityPinConflictRecord> {
        for entry in &mut self.provider {
            let source_key = entry.source();
            let Some(registry) = entry.registry.as_mut() else {
                continue;
            };
            if let Some(unpinned) = self.unpinned_registry_ratchets.remove(&source_key) {
                unpinned.merge_into_registry(registry).map_err(|source| {
                    RegistryIdentityPinConflictRecord {
                        provider: source_key,
                        source,
                    }
                })?;
            }
        }
        Ok(())
    }

    fn store_registry_ratchets(
        &mut self,
        source: &str,
        ratchets: RegistryRatchets,
    ) -> Result<(), RegistryIdentityPinConflict> {
        let source_key = canonical_lock_source(source);
        if let Some(registry) = self
            .provider
            .iter_mut()
            .find(|entry| Self::sources_match(&entry.source(), &source_key))
            .and_then(|entry| entry.registry.as_mut())
        {
            ratchets.merge_into_registry(registry)?;
            self.unpinned_registry_ratchets.remove(&source_key);
        } else {
            self.unpinned_registry_ratchets
                .merge(source_key, ratchets)?;
        }
        Ok(())
    }

    pub fn upsert(&mut self, entry: LockEntry<NoRegistryLock>) {
        self.upsert_entry(entry.into_stored());
    }

    #[cfg(test)]
    fn upsert_registry(
        &mut self,
        mut entry: LockEntry<RegistryLock>,
        host: RegistryHostLock,
    ) -> Result<(), RegistryIdentityPinConflict> {
        let source = entry.source();
        if let Some(registry) = entry.registry.as_mut() {
            let observed = self.known_registry_ratchets(&source)?;
            observed.merge_into_registry(registry)?;
            self.registry_host
                .insert(registry.resolved_hostname.clone(), host);
        }
        self.upsert_entry(entry);
        Ok(())
    }

    fn upsert_entry(&mut self, entry: LockEntry<RegistryLock>) {
        if entry.registry.is_some() {
            self.unpinned_registry_ratchets.remove(&entry.source());
        }
        let matching_source_count = self
            .provider
            .iter()
            .filter(|existing| Self::sources_match(&existing.source(), &entry.source()))
            .count();
        let matching_slot = self.provider.iter().position(|existing| {
            Self::sources_match(&existing.source(), &entry.source())
                && existing.kind.resolution_slot() == entry.kind.resolution_slot()
        });
        let replacement = matching_slot.or_else(|| {
            (matching_source_count == 1).then(|| {
                self.provider
                    .iter()
                    .position(|existing| Self::sources_match(&existing.source(), &entry.source()))
                    .expect("the source count proves a matching entry exists")
            })
        });
        if let Some(index) = replacement {
            let existing = &mut self.provider[index];
            let old_key = EgressArtifactKey::from_entry(existing);
            let egress = self.egress.remove(&old_key);
            let credentials = self.credentials.remove(&old_key);
            *existing = entry;
            if let Some(record) = credentials {
                self.credentials
                    .entry(EgressArtifactKey::from_entry(existing))
                    .or_insert(record);
            }
            if let Some(egress) = egress {
                self.egress
                    .entry(EgressArtifactKey::from_entry(existing))
                    .or_insert(egress);
            }
        } else {
            self.provider.push(entry);
        }
    }
}

/// Failure to derive the only hostname permission accepted by a runtime
/// provider instance from the installed bytes and the project lock.
#[derive(Debug)]
pub enum LockedEgressLoadError {
    LockFile(LockFileError),
}

impl fmt::Display for LockedEgressLoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockFile(source) => source.fmt(formatter),
        }
    }
}

impl std::error::Error for LockedEgressLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::LockFile(source) => source.source(),
        }
    }
}

/// Load the optional egress record for the canonical source of these exact
/// verified bytes. The host binds it to the declaration from the same load.
pub fn load_locked_egress(
    project_dir: &ResolvedPath,
    load: &VerifiedLoad,
) -> Result<Option<crate::LockedEgress>, LockedEgressLoadError> {
    let Some(loaded) = LockFile::load(project_dir).map_err(LockedEgressLoadError::LockFile)? else {
        return Ok(None);
    };
    let lock_file = loaded;
    let source = crate::CanonicalSource::from_load(load);
    Ok(lock_file.locked_egress_for_artifact(&source, load.artifact().sha256(), project_dir))
}

/// Select a credential record using the exact loaded source and artifact.
pub fn load_locked_credentials(
    project: &ResolvedPath,
    declaration: &crate::VerifiedCredentialDeclaration,
) -> Result<Option<crate::LockedCredentials>, LockFileError> {
    Ok(LockFile::load(project)?.and_then(|lock| lock.locked_credentials(declaration, project)))
}

#[cfg(test)]
fn load_lock_file_for_test(path: &Path) -> Result<Option<LockFile>, LockFileError> {
    LockFile::load_from_path(path)
}

/// The non-ratchet fields and validated sequence proof needed for a final
/// registry provider entry. Persisted ratchets remain absent: the upsert can
/// obtain them only from [`PersistentLockFile`].
struct RegistryProviderLockEntry {
    name: String,
    source: RemoteSourceKey,
    kind: LockEntryKind,
    sha256: String,
    registry: ResolvedRegistry,
    validated_sequence: ValidatedRegistrySequence,
}

/// A lock-file handle whose ratchet operations include the write that makes
/// accepted observations durable. The live [`LockFile`] is replaced only
/// after that write succeeds, so accepted registry security observations
/// cannot exist only in memory.
struct PersistentLockFile<'borrow, 'lock> {
    lock_file: &'borrow mut GuardedLockFile<'lock>,
}

impl<'borrow, 'lock> PersistentLockFile<'borrow, 'lock> {
    fn new(lock_file: &'borrow mut GuardedLockFile<'lock>) -> Self {
        Self { lock_file }
    }

    fn lock_file(&self) -> &LockFile {
        self.lock_file
    }

    fn install_lock(&self) -> &'lock ProviderInstallLock {
        self.lock_file.install_lock()
    }

    fn persist_lock_file_update(
        &mut self,
        observation: &str,
        update: impl FnOnce(&mut GuardedLockFile<'lock>) -> Result<(), String>,
    ) -> Result<(), String> {
        let path = self
            .lock_file
            .install_lock()
            .project_dir()
            .display()
            .join(PROVIDER_LOCK_FILE_NAME);
        let mut persisted = self.lock_file.clone_for_save();
        let result = update(&mut persisted).and_then(|()| {
            persisted.save().map_err(|error| {
                format!(
                    "Failed to persist registry {observation} observation to {}: {error}",
                    path
                )
            })
        });

        match result {
            Ok(()) => {
                *self.lock_file = persisted;
                Ok(())
            }
            Err(error) => {
                self.lock_file
                    .restore_registry_sequence_notices_from(&mut persisted);
                Err(error)
            }
        }
    }

    fn persist_registry_ratchets(
        &mut self,
        source: &RemoteSourceKey,
        observation: &str,
        update: impl FnOnce(&mut RegistryRatchets) -> Result<(), String>,
    ) -> Result<(), String> {
        self.persist_lock_file_update(observation, |persisted| {
            let mut ratchets = persisted
                .known_registry_ratchets_by_source_key(source)
                .map_err(|error| error.to_string())?;
            update(&mut ratchets)?;
            persisted
                .store_registry_ratchets(source.as_str(), ratchets)
                .map_err(|error| error.to_string())
        })
    }

    fn validate_and_record_registry_listing(
        &mut self,
        source: &RegistrySource,
        source_key: &RemoteSourceKey,
        versions: &RegistryVersions,
    ) -> Result<ValidatedRegistrySequence, String> {
        let locked = self
            .lock_file
            .known_registry_ratchets_by_source_key(source_key)
            .map_err(|error| error.to_string())?;
        let previous_sequence_state = self
            .lock_file
            .registry_sequence_previous_state_by_source_key(source_key);
        let validated = ValidatedRegistryListing::validate(
            source,
            versions,
            &locked,
            previous_sequence_state,
            self.lock_file.install_lock().project_dir(),
        )?;
        let (observations, validated_sequence) = validated.into_parts();

        if let Some(observations) = observations {
            self.persist_registry_ratchets(source_key, "validated listing", |ratchets| {
                *ratchets = ratchets
                    .clone()
                    .merge(&observations)
                    .map_err(|error| error.to_string())?;
                Ok(())
            })?;
        }
        Ok(validated_sequence)
    }

    fn record_registry_transparency_log_presence(
        &mut self,
        source: &RemoteSourceKey,
        present: bool,
    ) -> Result<(), String> {
        if !present {
            return Ok(());
        }
        self.persist_registry_ratchets(source, "transparency_log presence", |ratchets| {
            ratchets.transparency_log_present = true;
            Ok(())
        })
    }

    fn record_registry_signature_presence(
        &mut self,
        source: &RemoteSourceKey,
        present: bool,
    ) -> Result<(), String> {
        if !present {
            return Ok(());
        }
        self.persist_registry_ratchets(source, "signature presence", |ratchets| {
            ratchets.signature = ratchets
                .signature
                .merge(&RegistrySignatureProtection::Required(
                    SignerPinState::Unpinned,
                ))
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    }

    fn record_signer_acceptance(
        &mut self,
        source: &RemoteSourceKey,
        acceptance: SignerAcceptance,
    ) -> Result<(), String> {
        let next = acceptance.next;
        let verified = RegistryRatchets {
            signature: RegistrySignatureProtection::Required(next),
            ..RegistryRatchets::default()
        };
        self.persist_registry_ratchets(source, "verified signature", |ratchets| {
            *ratchets = ratchets
                .clone()
                .merge(&verified)
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    }

    fn upsert_registry_provider(&mut self, entry: RegistryProviderLockEntry) -> Result<(), String> {
        let RegistryProviderLockEntry {
            name,
            source,
            kind,
            sha256,
            registry,
            validated_sequence,
        } = entry;
        let ratchets = self
            .lock_file
            .known_registry_ratchets_by_source_key(&source)
            .map_err(|error| error.to_string())?;
        let registry_with_host =
            RegistryLock::from_resolved_registry(registry, ratchets, validated_sequence, &source);
        self.lock_file.upsert_registry_with_host(
            LockEntry {
                name,
                kind,
                sha256,
                registry: None,
            },
            registry_with_host,
        );
        Ok(())
    }
}

/// A resolved provider artifact path that is guaranteed to have a `.wasm`
/// extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WasmArtifactPath {
    // Byte-preserving bridge for locator APIs that still take `&Path`.
    path: PathBuf,
    io_locator: PersistedPath,
    display: DisplayPath,
}

impl WasmArtifactPath {
    pub(crate) fn new(path: PathBuf, provider_name: &str) -> Result<Self, String> {
        if path
            .extension()
            .is_some_and(|extension| extension == "wasm")
        {
            let display = DisplayPath::new(&path).map_err(|error| error.to_string())?;
            let io_locator = PersistedPath::new(&path).map_err(|error| error.to_string())?;
            Ok(Self {
                path,
                io_locator,
                display,
            })
        } else {
            Err(format!(
                "Provider '{provider_name}': native binaries are no longer supported. Use a .wasm component instead."
            ))
        }
    }

    pub fn as_path(&self) -> &Path {
        &self.path
    }

    pub fn display(&self) -> &DisplayPath {
        &self.display
    }

    pub(crate) fn io_locator(&self) -> &PersistedPath {
        &self.io_locator
    }

    /// Build the IO locator and diagnostic spelling together from the same child.
    pub(crate) fn in_project_cache(base_dir: &ResolvedPath, child: &Path) -> Self {
        let io_locator = base_dir
            .persisted_path()
            .join(child)
            .expect("an absolute cache locator has a nonempty path");
        Self {
            path: io_locator.to_path_buf(),
            io_locator,
            display: base_dir.display().join(child),
        }
    }

    /// Pin this complete locator without treating it as a project child.
    pub(crate) fn resolve(&self, project: &ResolvedPath) -> io::Result<ResolvedPath> {
        let locator = self.io_locator.to_path_buf();
        let base = project.persisted_path().to_path_buf();
        match locator.strip_prefix(&base) {
            Ok(child) => project.join(child),
            Err(_) => self.io_locator.resolve(),
        }
    }
}

impl AsRef<Path> for WasmArtifactPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl std::ops::Deref for WasmArtifactPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.as_path()
    }
}

/// An installed provider artifact together with the resolution provenance that
/// selected it. [`InstalledProvider::load_with`] gives the loader a single
/// [`VerifiedLoad`] that binds the bytes retained from lookup (and verified
/// there for lock-controlled artifacts) to their resolver-derived identity.
/// [`InstalledProvider::path`] is for display and provenance only.
///
/// Lock provenance also has no public attachment constructor:
///
/// ```compile_fail,E0624
/// use carina_provider_resolver::{InstalledProvider, VerifiedArtifact};
/// # let artifact: VerifiedArtifact = panic!();
/// let installed = InstalledProvider::from_verified(artifact, "aws".to_string());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledProvider {
    artifact: InstalledArtifact,
    provider_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InstalledArtifact {
    LockFile(Box<VerifiedArtifact>),
    File(Box<InstalledFileArtifact>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstalledFileArtifact {
    path: WasmArtifactPath,
    bytes: ProviderArtifactBytes,
    source: FileSource,
    source_path: ResolvedPath,
    consent_source: carina_core::paths::DisplayPath,
    project_dir: ResolvedPath,
}

impl InstalledProvider {
    pub fn path(&self) -> &WasmArtifactPath {
        match &self.artifact {
            InstalledArtifact::LockFile(artifact) => artifact.path(),
            InstalledArtifact::File(artifact) => &artifact.path,
        }
    }

    pub fn provenance(&self) -> ProviderArtifactProvenance {
        match &self.artifact {
            InstalledArtifact::LockFile(artifact) => ProviderArtifactProvenance::LockFile {
                project_dir: artifact.project_dir().source_label(),
                pin: artifact.pin().clone(),
            },
            InstalledArtifact::File(artifact) => ProviderArtifactProvenance::File {
                source: ProviderSource::File(artifact.source.clone()).to_string(),
            },
        }
    }

    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    pub(crate) fn from_verified(artifact: VerifiedArtifact, provider_name: String) -> Self {
        Self {
            artifact: InstalledArtifact::LockFile(Box::new(artifact)),
            provider_name,
        }
    }

    pub(crate) fn file_source(
        path: WasmArtifactPath,
        provider_name: String,
        source: FileSource,
        project_dir: &ResolvedPath,
    ) -> Result<Self, String> {
        let io_path = path
            .resolve(project_dir)
            .map_err(|error| error.to_string())?;
        Self::file_source_at(path, provider_name, source, project_dir, &io_path)
    }

    fn file_source_at(
        path: WasmArtifactPath,
        provider_name: String,
        source: FileSource,
        project_dir: &ResolvedPath,
        io_path: &ResolvedPath,
    ) -> Result<Self, String> {
        let project_dir = project_dir.clone();
        let bytes = ProviderArtifactBytes::read(io_path).map_err(|error| {
            format!(
                "Failed to read provider artifact {}: {error}",
                path.display()
            )
        })?;
        let source_display = carina_core::paths::DisplayPath::new(source.path())
            .map_err(|error| error.to_string())?;
        let source_path = project_dir.join_display(&source_display).map_err(|error| {
            format!("Failed to locate provider source {source_display}: {error}")
        })?;
        let consent_source = source_path
            .persisted_path()
            .lexical_relative_to(project_dir.persisted_path())
            .ok_or_else(|| {
                format!(
                    "Failed to derive project-relative provider source {source_display}: file provider and project directory are on different filesystem roots"
                )
            })?;
        Ok(Self {
            artifact: InstalledArtifact::File(Box::new(InstalledFileArtifact {
                path,
                bytes,
                source,
                source_path,
                consent_source,
                project_dir,
            })),
            provider_name,
        })
    }

    fn artifact_bytes(&self) -> ProviderArtifactBytes {
        match &self.artifact {
            InstalledArtifact::LockFile(artifact) => artifact.bytes().clone(),
            InstalledArtifact::File(artifact) => artifact.bytes.clone(),
        }
    }

    fn load_identity(&self, trust: ProviderTrust) -> ProviderLoadIdentity {
        let source = match &self.artifact {
            InstalledArtifact::LockFile(artifact) => ProviderLoadSource::Remote {
                source: artifact.source().clone(),
            },
            InstalledArtifact::File(artifact) => ProviderLoadSource::local_file(
                &artifact.source_path,
                artifact.consent_source.clone(),
            ),
        };
        ProviderLoadIdentity::new(self.provider_name.clone(), trust, source)
    }

    fn verified_load<E>(
        &self,
        user_dirs: &UserDirs,
    ) -> Result<VerifiedLoad, ProviderArtifactLoadError<E>> {
        let trust = match &self.artifact {
            InstalledArtifact::LockFile(artifact) => remote_provider_trust(user_dirs, artifact)
                .map_err(|problem| {
                    self.with_failure(ProviderArtifactLoadFailure::UserTrust(Box::new(
                        UnusableUserTrustRecord {
                            provider_source: artifact.source().clone(),
                            project_dir: artifact.project_dir().display().clone(),
                            problem,
                        },
                    )))
                })?,
            InstalledArtifact::File(_) => ProviderTrust::untrusted(),
        };
        let identity = self.load_identity(trust);
        let bytes = self.artifact_bytes();
        let artifact = match &self.artifact {
            InstalledArtifact::LockFile(artifact) => {
                LoadedArtifactIdentity::locked(&bytes, artifact.source().clone(), artifact.pin())
            }
            InstalledArtifact::File(_) => LoadedArtifactIdentity::file(&bytes),
        };
        Ok(VerifiedLoad::new(bytes, identity, artifact))
    }

    /// Attach this artifact's provenance to a load failure without flattening
    /// the underlying error. Display always renders the load error first.
    pub fn with_load_error<E>(&self, error: E) -> ProviderArtifactLoadError<E> {
        self.with_failure(ProviderArtifactLoadFailure::Loader(Box::new(error)))
    }

    fn with_failure<E>(
        &self,
        error: ProviderArtifactLoadFailure<E>,
    ) -> ProviderArtifactLoadError<E> {
        ProviderArtifactLoadError {
            error,
            provider_name: self.provider_name.clone(),
            artifact_path: self.path().display().clone(),
            provenance: Box::new(self.provenance()),
        }
    }

    /// Load through a caller-supplied async function, supplying one value that
    /// binds verified artifact bytes to the resolver-owned load identity while
    /// making provenance attachment mandatory on the error path.
    pub async fn load_with<T, E, F, Fut>(
        &self,
        user_dirs: &UserDirs,
        loader: F,
    ) -> Result<T, ProviderArtifactLoadError<E>>
    where
        F: FnOnce(VerifiedLoad) -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        let load = self.verified_load(user_dirs)?;
        loader(load)
            .await
            .map_err(|error| self.with_load_error(error))
    }
}

fn remote_provider_trust(
    user_dirs: &UserDirs,
    artifact: &VerifiedArtifact,
) -> Result<ProviderTrust, UserTrustRecordError> {
    // Missing origin evidence requires explicit consent; unusable evidence
    // prevents loading. A source label or project-owned lock signer cannot
    // grant automatic consent.
    Ok(
        load_user_verified_identity(user_dirs, artifact.sha256(), artifact.source())?
            .and_then(|identity| ProviderTrust::from_verified_remote(&identity))
            .unwrap_or_else(ProviderTrust::untrusted),
    )
}

/// Where an installed provider artifact came from. Locked variants cannot
/// represent `file://`, so only lock-controlled artifacts can produce a stale
/// lock hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderArtifactProvenance {
    LockFile {
        project_dir: PathBuf,
        pin: LockedProviderPin,
    },
    File {
        source: String,
    },
}

/// The lock-entry modes that can select a cached provider artifact.
/// [`LockEntryKind::File { .. }`] is deliberately absent: file artifacts have their
/// own provenance variant and are never candidates for a stale-lock hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockedProviderPin {
    Version {
        version: String,
        constraint: Option<String>,
    },
    GithubRelease {
        version: String,
        tag: ReleaseTag,
        asset_id: AssetId,
        constraint: Option<String>,
    },
    Revision {
        revision: String,
        resolved_sha: CommitSha,
        artifact_id: ArtifactId,
    },
    RegistryRevision {
        revision: String,
        version: String,
    },
}

impl fmt::Display for LockedProviderPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockedProviderPin::Version {
                version,
                constraint,
            } => {
                write!(f, "version {version}")?;
                if let Some(constraint) = constraint {
                    write!(f, ", constraint {constraint}")?;
                }
                Ok(())
            }
            LockedProviderPin::GithubRelease {
                version,
                tag,
                asset_id,
                constraint,
            } => {
                write!(
                    f,
                    "GitHub release {version}, tag {tag}, asset id {asset_id}"
                )?;
                if let Some(constraint) = constraint {
                    write!(f, ", constraint {constraint}")?;
                }
                Ok(())
            }
            LockedProviderPin::Revision {
                revision,
                resolved_sha,
                artifact_id,
            } => write!(
                f,
                "revision {revision}, resolved_sha {resolved_sha}, artifact_id {artifact_id}"
            ),
            LockedProviderPin::RegistryRevision { revision, version } => {
                write!(f, "registry revision {revision}, version {version}")
            }
        }
    }
}

impl fmt::Display for ProviderArtifactProvenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderArtifactProvenance::LockFile { project_dir, pin } => {
                let lock_path = provider_lock_path(project_dir);
                write!(
                    f,
                    "provider resolved from {} ({pin}); if this lock is stale, run `{}`",
                    lock_path.display(),
                    ProjectCommand::new("init --upgrade", project_dir)
                )
            }
            ProviderArtifactProvenance::File { source } => write!(
                f,
                "provider resolved from {source}; file providers are not controlled by carina-providers.lock"
            ),
        }
    }
}

/// A provider load failure that retains both the typed underlying error and
/// the artifact provenance selected by the resolver.
#[derive(Debug)]
pub struct ProviderArtifactLoadError<E> {
    error: ProviderArtifactLoadFailure<E>,
    provider_name: String,
    artifact_path: DisplayPath,
    provenance: Box<ProviderArtifactProvenance>,
}

#[derive(Debug)]
enum ProviderArtifactLoadFailure<E> {
    UserTrust(Box<UnusableUserTrustRecord>),
    Loader(Box<E>),
}

impl<E: fmt::Display> fmt::Display for ProviderArtifactLoadFailure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserTrust(error) => error.fmt(f),
            Self::Loader(error) => error.fmt(f),
        }
    }
}

#[derive(Debug)]
struct UnusableUserTrustRecord {
    provider_source: RemoteSourceKey,
    project_dir: DisplayPath,
    problem: UserTrustRecordError,
}

impl fmt::Display for UnusableUserTrustRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "provider source {} verification record is unusable: {}; run `{}`",
            self.provider_source,
            self.problem.display_chain(),
            ProjectCommand::for_display_path("init", &self.project_dir)
        )
    }
}

impl<E> ProviderArtifactLoadError<E> {
    pub fn loader_error(&self) -> Option<&E> {
        match &self.error {
            ProviderArtifactLoadFailure::UserTrust(_) => None,
            ProviderArtifactLoadFailure::Loader(error) => Some(error.as_ref()),
        }
    }
}

impl<E: fmt::Display> fmt::Display for ProviderArtifactLoadError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}\nProvider: {}\nArtifact: {}\n{}",
            self.error, self.provider_name, self.artifact_path, self.provenance
        )
    }
}

// Loader and trust-record diagnostics render their own chain with provenance
// for CLI and LSP, so exposing a source would duplicate the rendered details.
impl<E: std::error::Error + 'static> std::error::Error for ProviderArtifactLoadError<E> {}

fn missing_locked_artifact_error(
    base_dir: &Path,
    pin: &LockedProviderPin,
    requested_revision: Option<&str>,
) -> String {
    let command = ProjectCommand::new("init", base_dir);
    let lock_path = provider_lock_path(base_dir);
    let action = match requested_revision {
        Some(revision) => {
            format!("not installed. Run `{command}` to install (revision: {revision})")
        }
        None => format!("not installed. Run `{command}`"),
    };
    format!(
        "{action}\nConsulted {} ({pin}), but its artifact is missing.",
        lock_path.display()
    )
}

// Registry sequence advances only when the canonical version-set digest changes;
// timestamp-only re-issues reuse it. Once a successful resolve establishes an
// anchor, later successful pins can advance it by at most this amount. A failed
// observation cannot move that anchor, and true first contact has no numeric base.
const MAX_SEQUENCE_FAST_FORWARD: u64 = 1_000_000;
const MAX_SIGNATURE_BUNDLE_BYTES: usize = 1024 * 1024;

/// Per-provider security state or immutable protocol rule that can cause a
/// registry response to be refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderLockState {
    // Current refusals consult the sequence anchor or presence bit, but the
    // independently persisted observation is still cleared by re-bootstrap.
    #[cfg_attr(not(test), allow(dead_code))]
    SequenceObservation,
    SequenceReferencePoint,
    SequencePresence,
    SignerPins,
    SignaturePresence,
    ValidUntilPresence,
    TransparencyLogPresence,
    YankedFlag,
    ShasumPin,
    HostnamePin,
    StableSourceRefRule,
}

#[cfg(test)]
#[repr(usize)]
enum ProviderLockStateIndex {
    SequenceObservation,
    SequenceReferencePoint,
    SequencePresence,
    SignerPins,
    SignaturePresence,
    ValidUntilPresence,
    TransparencyLogPresence,
    YankedFlag,
    ShasumPin,
    HostnamePin,
    StableSourceRefRule,
    Count,
}

#[cfg(test)]
const PROVIDER_LOCK_STATE_COUNT: usize = ProviderLockStateIndex::Count as usize;

impl ProviderLockState {
    #[cfg(test)]
    const ALL: [Self; PROVIDER_LOCK_STATE_COUNT] = [
        Self::SequenceObservation,
        Self::SequenceReferencePoint,
        Self::SequencePresence,
        Self::SignerPins,
        Self::SignaturePresence,
        Self::ValidUntilPresence,
        Self::TransparencyLogPresence,
        Self::YankedFlag,
        Self::ShasumPin,
        Self::HostnamePin,
        Self::StableSourceRefRule,
    ];

    #[cfg(test)]
    const fn index(self) -> usize {
        match self {
            Self::SequenceObservation => ProviderLockStateIndex::SequenceObservation as usize,
            Self::SequenceReferencePoint => ProviderLockStateIndex::SequenceReferencePoint as usize,
            Self::SequencePresence => ProviderLockStateIndex::SequencePresence as usize,
            Self::SignerPins => ProviderLockStateIndex::SignerPins as usize,
            Self::SignaturePresence => ProviderLockStateIndex::SignaturePresence as usize,
            Self::ValidUntilPresence => ProviderLockStateIndex::ValidUntilPresence as usize,
            Self::TransparencyLogPresence => {
                ProviderLockStateIndex::TransparencyLogPresence as usize
            }
            Self::YankedFlag => ProviderLockStateIndex::YankedFlag as usize,
            Self::ShasumPin => ProviderLockStateIndex::ShasumPin as usize,
            Self::HostnamePin => ProviderLockStateIndex::HostnamePin as usize,
            Self::StableSourceRefRule => ProviderLockStateIndex::StableSourceRefRule as usize,
        }
    }
}

/// Per-host security state that can cause registry discovery to be refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostLockState {
    DiscoveryPin,
    LegacyDiscoveryValues,
}

#[cfg(test)]
#[repr(usize)]
enum HostLockStateIndex {
    DiscoveryPin,
    LegacyDiscoveryValues,
    Count,
}

#[cfg(test)]
const HOST_LOCK_STATE_COUNT: usize = HostLockStateIndex::Count as usize;

impl HostLockState {
    #[cfg(test)]
    const ALL: [Self; HOST_LOCK_STATE_COUNT] = [Self::DiscoveryPin, Self::LegacyDiscoveryValues];

    #[cfg(test)]
    const fn index(self) -> usize {
        match self {
            Self::DiscoveryPin => HostLockStateIndex::DiscoveryPin as usize,
            Self::LegacyDiscoveryValues => HostLockStateIndex::LegacyDiscoveryValues as usize,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderRefusalTarget {
    source_key: String,
    project_dir: PathBuf,
}

impl ProviderRefusalTarget {
    fn new(source_key: impl Into<String>, project_dir: impl Into<PathBuf>) -> Self {
        Self {
            source_key: source_key.into(),
            project_dir: project_dir.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HostRefusalTarget {
    host: String,
    project_dir: PathBuf,
}

impl HostRefusalTarget {
    fn new(host: impl Into<String>, project_dir: impl Into<PathBuf>) -> Self {
        Self {
            host: host.into(),
            project_dir: project_dir.into(),
        }
    }
}

mod recovery {
    use super::{
        HostLockState, HostRefusalTarget, Path, ProjectCommand, ProviderLockState,
        ProviderRefusalTarget, fmt,
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ProviderRecovery {
        Rebootstrap,
        IdentityRepin,
    }

    impl ProviderRecovery {
        #[cfg(test)]
        pub(super) const ALL: [Self; 2] = [Self::Rebootstrap, Self::IdentityRepin];

        const fn subcommand(self) -> &'static str {
            match self {
                Self::Rebootstrap => "providers re-bootstrap",
                Self::IdentityRepin => "providers repin-identity",
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum HostRecovery {
        DiscoveryRepin,
    }

    impl HostRecovery {
        #[cfg(test)]
        pub(super) const ALL: [Self; 1] = [Self::DiscoveryRepin];

        const fn subcommand(self) -> &'static str {
            match self {
                Self::DiscoveryRepin => "providers repin-discovery",
            }
        }
    }

    #[cfg(test)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum RecoveryKind {
        Rebootstrap,
        IdentityRepin,
        DiscoveryRepin,
    }

    impl ProviderLockState {
        pub(super) const fn cleared_by(self) -> Option<ProviderRecovery> {
            match self {
                Self::SequenceObservation
                | Self::SequenceReferencePoint
                | Self::SequencePresence => Some(ProviderRecovery::Rebootstrap),
                Self::SignerPins => Some(ProviderRecovery::IdentityRepin),
                Self::SignaturePresence
                | Self::ValidUntilPresence
                | Self::TransparencyLogPresence
                | Self::YankedFlag
                | Self::ShasumPin
                | Self::HostnamePin
                | Self::StableSourceRefRule => None,
            }
        }
    }

    impl HostLockState {
        pub(super) const fn cleared_by(self) -> Option<HostRecovery> {
            match self {
                Self::DiscoveryPin | Self::LegacyDiscoveryValues => {
                    Some(HostRecovery::DiscoveryRepin)
                }
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RemediationKind<'a> {
        Provider(
            ProviderRecovery,
            ProviderLockState,
            &'a ProviderRefusalTarget,
        ),
        Host(HostRecovery, HostLockState, &'a HostRefusalTarget),
    }

    /// A recovery paired with the only target scope accepted by that operation.
    /// Its private representation makes derivation from a lock-state cause the
    /// only construction path.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Remediation<'a>(RemediationKind<'a>);

    impl<'a> Remediation<'a> {
        pub(super) const fn for_provider(
            cause: ProviderLockState,
            target: &'a ProviderRefusalTarget,
        ) -> Option<Self> {
            match cause.cleared_by() {
                Some(operation) => Some(Self(RemediationKind::Provider(operation, cause, target))),
                None => None,
            }
        }

        pub(super) const fn for_host(
            cause: HostLockState,
            target: &'a HostRefusalTarget,
        ) -> Option<Self> {
            match cause.cleared_by() {
                Some(operation) => Some(Self(RemediationKind::Host(operation, cause, target))),
                None => None,
            }
        }

        pub(super) fn command(self) -> ProjectCommand<'a> {
            match self.0 {
                RemediationKind::Provider(operation, _, target) => {
                    ProjectCommand::new(operation.subcommand(), &target.project_dir)
                        .with_argument(&target.source_key)
                }
                RemediationKind::Host(operation, _, target) => {
                    ProjectCommand::new(operation.subcommand(), &target.project_dir)
                        .with_argument(&target.host)
                }
            }
        }

        pub(super) fn same_operation_and_target(self, other: Self) -> bool {
            match (self.0, other.0) {
                (
                    RemediationKind::Provider(operation, _, target),
                    RemediationKind::Provider(other_operation, _, other_target),
                ) => operation == other_operation && target == other_target,
                (
                    RemediationKind::Host(operation, _, target),
                    RemediationKind::Host(other_operation, _, other_target),
                ) => operation == other_operation && target == other_target,
                (RemediationKind::Provider(_, _, _), RemediationKind::Host(_, _, _))
                | (RemediationKind::Host(_, _, _), RemediationKind::Provider(_, _, _)) => false,
            }
        }

        fn project_dir(self) -> &'a Path {
            match self.0 {
                RemediationKind::Provider(_, _, target) => &target.project_dir,
                RemediationKind::Host(_, _, target) => &target.project_dir,
            }
        }

        #[cfg(test)]
        pub(super) const fn subcommand(self) -> &'static str {
            match self.0 {
                RemediationKind::Provider(operation, _, _) => operation.subcommand(),
                RemediationKind::Host(operation, _, _) => operation.subcommand(),
            }
        }

        #[cfg(test)]
        pub(super) const fn kind(self) -> RecoveryKind {
            match self.0 {
                RemediationKind::Provider(ProviderRecovery::Rebootstrap, _, _) => {
                    RecoveryKind::Rebootstrap
                }
                RemediationKind::Provider(ProviderRecovery::IdentityRepin, _, _) => {
                    RecoveryKind::IdentityRepin
                }
                RemediationKind::Host(HostRecovery::DiscoveryRepin, _, _) => {
                    RecoveryKind::DiscoveryRepin
                }
            }
        }

        pub(super) fn fmt(self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            let command = self.command();
            let init = ProjectCommand::new("init", self.project_dir());
            match self.0 {
                RemediationKind::Provider(ProviderRecovery::Rebootstrap, _, _) => write!(
                    formatter,
                    "After verifying out-of-band that resetting registry freshness is intended, run `{command}` to clear only the persisted sequence observation, anchor and presence record, then re-run `{init}`."
                ),
                RemediationKind::Provider(ProviderRecovery::IdentityRepin, _, _) => write!(
                    formatter,
                    "After verifying out-of-band that the signing-identity change is intended, run `{command}` to clear only the identity pin, then re-run `{init}` to acquire and verify a new pin."
                ),
                RemediationKind::Host(
                    HostRecovery::DiscoveryRepin,
                    HostLockState::DiscoveryPin,
                    _,
                ) => write!(
                    formatter,
                    "After verifying out-of-band that the change to the pinned discovery values (today, the resolved API base) is intended, run `{command}` to clear only those host discovery values, then re-run `{init}` to acquire and verify new values."
                ),
                RemediationKind::Host(
                    HostRecovery::DiscoveryRepin,
                    HostLockState::LegacyDiscoveryValues,
                    _,
                ) => write!(
                    formatter,
                    "After verifying out of band that discarding this host's legacy discovery values is intended, run `{command}` to clear only those legacy host discovery values, then re-run `{init}`."
                ),
            }
        }
    }
}

use recovery::Remediation;

#[cfg(test)]
use recovery::{HostRecovery, ProviderRecovery, RecoveryKind};

#[derive(Debug, Clone, Copy)]
enum ScopedRegistryRefusal<'a> {
    Provider {
        cause: ProviderLockState,
        target: &'a ProviderRefusalTarget,
    },
    Host {
        cause: HostLockState,
        target: &'a HostRefusalTarget,
    },
}

impl<'a> ScopedRegistryRefusal<'a> {
    fn recovery(self) -> Option<Remediation<'a>> {
        match self {
            Self::Provider { cause, target } => Remediation::for_provider(cause, target),
            Self::Host { cause, target } => Remediation::for_host(cause, target),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RegistryRefusal {
    SequenceFieldDisappeared {
        target: ProviderRefusalTarget,
    },
    SequenceRollback {
        previous: u64,
        current: u64,
        target: ProviderRefusalTarget,
    },
    SequenceFastForward {
        anchor: u64,
        current: u64,
        target: ProviderRefusalTarget,
    },
    YankedFlagDisappeared {
        versions: Vec<String>,
        target: ProviderRefusalTarget,
    },
    ValidUntilFieldDisappeared {
        target: ProviderRefusalTarget,
    },
    DiscoveryMigrationAuthorizationRequired {
        target: HostRefusalTarget,
    },
    DiscoveryPinMismatch {
        pinned: String,
        resolved: String,
        target: HostRefusalTarget,
    },
    ShasumPinMismatch {
        version: String,
        locked: String,
        resolved: String,
        intent: PublishedVersionIntent,
        target: ProviderRefusalTarget,
    },
    HostnamePinMismatch {
        locked: String,
        resolved: String,
        target: ProviderRefusalTarget,
    },
    SignatureFieldDisappeared {
        target: ProviderRefusalTarget,
    },
    TransparencyLogFieldDisappeared {
        target: ProviderRefusalTarget,
    },
    Signer {
        rejection: SignerRejection,
        target: ProviderRefusalTarget,
    },
}

impl RegistryRefusal {
    fn from_signer_rejection(
        rejection: SignerRejection,
        source: &str,
        project_dir: &ResolvedPath,
    ) -> Self {
        Self::Signer {
            rejection,
            target: ProviderRefusalTarget::new(source, project_dir.source_label()),
        }
    }

    fn scoped(&self) -> ScopedRegistryRefusal<'_> {
        match self {
            Self::SequenceFieldDisappeared { target, .. } => ScopedRegistryRefusal::Provider {
                cause: ProviderLockState::SequencePresence,
                target,
            },
            Self::SequenceRollback { target, .. } | Self::SequenceFastForward { target, .. } => {
                ScopedRegistryRefusal::Provider {
                    cause: ProviderLockState::SequenceReferencePoint,
                    target,
                }
            }
            Self::YankedFlagDisappeared { target, .. } => ScopedRegistryRefusal::Provider {
                cause: ProviderLockState::YankedFlag,
                target,
            },
            Self::ValidUntilFieldDisappeared { target, .. } => ScopedRegistryRefusal::Provider {
                cause: ProviderLockState::ValidUntilPresence,
                target,
            },
            Self::DiscoveryMigrationAuthorizationRequired { target, .. } => {
                ScopedRegistryRefusal::Host {
                    cause: HostLockState::LegacyDiscoveryValues,
                    target,
                }
            }
            Self::DiscoveryPinMismatch { target, .. } => ScopedRegistryRefusal::Host {
                cause: HostLockState::DiscoveryPin,
                target,
            },
            Self::ShasumPinMismatch { target, .. } => ScopedRegistryRefusal::Provider {
                cause: ProviderLockState::ShasumPin,
                target,
            },
            Self::SignatureFieldDisappeared { target, .. } => ScopedRegistryRefusal::Provider {
                cause: ProviderLockState::SignaturePresence,
                target,
            },
            Self::HostnamePinMismatch { target, .. } => ScopedRegistryRefusal::Provider {
                cause: ProviderLockState::HostnamePin,
                target,
            },
            Self::TransparencyLogFieldDisappeared { target, .. } => {
                ScopedRegistryRefusal::Provider {
                    cause: ProviderLockState::TransparencyLogPresence,
                    target,
                }
            }
            Self::Signer { rejection, target } => {
                let cause = match rejection {
                    SignerRejection::StableSourceRef { .. } => {
                        ProviderLockState::StableSourceRefRule
                    }
                    SignerRejection::SourceMismatch { .. } | SignerRejection::Workflow { .. } => {
                        ProviderLockState::SignerPins
                    }
                };
                ScopedRegistryRefusal::Provider { cause, target }
            }
        }
    }

    fn recovery(&self) -> Option<Remediation<'_>> {
        self.scoped().recovery()
    }

    fn fmt_reason(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SequenceFieldDisappeared { target } => write!(
                formatter,
                "registry sequence field disappeared for {}",
                target.source_key
            ),
            Self::SequenceRollback {
                previous,
                current,
                target,
            } => write!(
                formatter,
                "registry sequence rollback for {}: previous {previous}, got {current}",
                target.source_key
            ),
            Self::SequenceFastForward {
                anchor,
                current,
                target,
            } => write!(
                formatter,
                "registry sequence fast-forward for {} is too large: established anchor {anchor}, got {current}",
                target.source_key
            ),
            Self::YankedFlagDisappeared { versions, target } => write!(
                formatter,
                "registry yanked flag disappeared for {} version(s): {}",
                target.source_key,
                versions.join(", ")
            ),
            Self::ValidUntilFieldDisappeared { target } => write!(
                formatter,
                "registry valid_until field disappeared for {}",
                target.source_key
            ),
            Self::DiscoveryMigrationAuthorizationRequired { target } => write!(
                formatter,
                "registry discovery for host {} is blocked because its legacy lock-format migration requires operator authorization",
                target.host
            ),
            Self::DiscoveryPinMismatch {
                pinned,
                resolved,
                target,
            } => write!(
                formatter,
                "registry pinned discovery values mismatch for host {}: pinned providers.v1 was {pinned}; resolved providers.v1 is {resolved}",
                target.host
            ),
            Self::ShasumPinMismatch {
                version,
                locked,
                resolved,
                target,
                ..
            } => write!(
                formatter,
                "registry shasum pin mismatch for {}@{version}: lock has {locked}, registry returned {resolved}",
                target.source_key
            ),
            Self::HostnamePinMismatch {
                locked,
                resolved,
                target,
            } => write!(
                formatter,
                "registry hostname pin mismatch for {}: lock has {locked}, resolved {resolved}",
                target.source_key
            ),
            Self::SignatureFieldDisappeared { target } => write!(
                formatter,
                "the resolved version of {} has no registry signature, but carina-providers.lock records signatures as required for this provider; downgrades from signed to unsigned versions are refused and have no override",
                target.source_key
            ),
            Self::TransparencyLogFieldDisappeared { target } => write!(
                formatter,
                "registry transparency_log field disappeared for {}",
                target.source_key
            ),
            Self::Signer { rejection, .. } => {
                write!(
                    formatter,
                    "{rejection}; signature verification has no override"
                )
            }
        }
    }
}

impl fmt::Display for RegistryRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_reason(formatter)?;
        formatter.write_str(". ")?;
        if let Self::ShasumPinMismatch { intent, target, .. } = self {
            // Selecting another published version leaves this pin intact;
            // none of the protocol's recovery operations clears the refusal.
            return formatter.write_str(
                &intent
                    .replacement_remedy(ProjectCommand::new("init --upgrade", &target.project_dir)),
            );
        }
        match self.recovery() {
            Some(remediation) => remediation.fmt(formatter),
            None => formatter.write_str("No sanctioned recovery operation clears this refusal."),
        }
    }
}

impl std::error::Error for RegistryRefusal {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RegistryRefusals {
    first: RegistryRefusal,
    rest: Vec<RegistryRefusal>,
}

impl RegistryRefusals {
    fn new(first: RegistryRefusal) -> Self {
        Self {
            first,
            rest: Vec::new(),
        }
    }

    fn insert(refusals: &mut Option<Self>, refusal: RegistryRefusal) {
        match refusals {
            Some(refusals) => refusals.rest.push(refusal),
            None => *refusals = Some(Self::new(refusal)),
        }
    }

    fn iter(&self) -> impl Iterator<Item = &RegistryRefusal> {
        std::iter::once(&self.first).chain(&self.rest)
    }
}

impl fmt::Display for RegistryRefusals {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.rest.is_empty() {
            return self.first.fmt(formatter);
        }

        formatter.write_str("Registry response was refused for multiple reasons: ")?;
        for (index, refusal) in self.iter().enumerate() {
            if index > 0 {
                formatter.write_str("; ")?;
            }
            refusal.fmt_reason(formatter)?;
        }
        formatter.write_str(". ")?;

        let mut remediations = Vec::new();
        for refusal in self.iter() {
            let Some(remediation) = refusal.recovery() else {
                return formatter
                    .write_str("No sanctioned recovery operation clears all of these refusals.");
            };
            if !remediations
                .iter()
                .any(|existing| remediation.same_operation_and_target(*existing))
            {
                remediations.push(remediation);
            }
        }
        for (index, remediation) in remediations.into_iter().enumerate() {
            if index > 0 {
                formatter.write_str(" ")?;
            }
            remediation.fmt(formatter)?;
        }
        Ok(())
    }
}

impl std::error::Error for RegistryRefusals {}

/// A registry whose hostname and API base were resolved through §1 discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedRegistry {
    hostname: String,
    discovery_pin: RegistryDiscoveryPin,
}

impl ResolvedRegistry {
    fn api_base_url(&self) -> &str {
        self.discovery_pin.api_base_url()
    }
}

mod registry_resource_url {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct RegistryResourceUrl(String);

    #[derive(Debug)]
    pub(super) enum RegistryResourceUrlError {
        Invalid(url::ParseError),
        MustUseHttps,
        MustHaveHost,
        ContainsUserinfo,
    }

    impl RegistryResourceUrl {
        #[cfg(test)]
        pub(super) fn loopback_for_test(raw: &str) -> Self {
            let url = url::Url::parse(raw).unwrap();
            assert_eq!(url.scheme(), "http");
            assert_eq!(url.host_str(), Some("127.0.0.1"));
            Self(raw.into())
        }

        pub(super) fn parse(raw: &str) -> Result<Self, RegistryResourceUrlError> {
            let parsed = url::Url::parse(raw).map_err(RegistryResourceUrlError::Invalid)?;
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(RegistryResourceUrlError::ContainsUserinfo);
            }
            if parsed.scheme() != "https" {
                return Err(RegistryResourceUrlError::MustUseHttps);
            }
            if !super::is_absolute_https_url(&parsed) {
                return Err(RegistryResourceUrlError::MustHaveHost);
            }
            Ok(Self(raw.to_owned()))
        }

        pub(super) fn as_str(&self) -> &str {
            &self.0
        }
    }
}

use registry_resource_url::{RegistryResourceUrl, RegistryResourceUrlError};

fn parse_registry_resource_url(
    raw: &str,
    description: &str,
) -> Result<RegistryResourceUrl, String> {
    RegistryResourceUrl::parse(raw).map_err(|error| match error {
        RegistryResourceUrlError::Invalid(source) => {
            format!("{description} must be an absolute HTTPS URL: {source}")
        }
        RegistryResourceUrlError::MustUseHttps => {
            // Keep only scheme and host: even a path may contain credentials.
            let location = url::Url::parse(raw)
                .map(|url| {
                    format!(
                        "{}://{}",
                        url.scheme(),
                        url.host_str().unwrap_or("unknown host")
                    )
                })
                .unwrap_or_else(|_| "unknown host".into());
            format!("{description} must use HTTPS: {location}")
        }
        RegistryResourceUrlError::MustHaveHost => {
            format!("{description} must be an absolute HTTPS URL with a host")
        }
        RegistryResourceUrlError::ContainsUserinfo => {
            format!("{description} must not contain userinfo")
        }
    })
}

#[derive(Debug, Clone, Copy)]
enum RegistryHttpRequest<'a> {
    Discovery(&'a str),
    Resource(&'a RegistryResourceUrl),
}

impl<'a> RegistryHttpRequest<'a> {
    fn url(self) -> &'a str {
        match self {
            Self::Discovery(url) => url,
            Self::Resource(url) => url.as_str(),
        }
    }
}

#[derive(Debug, Clone)]
enum HttpResponse {
    Success { body: Vec<u8> },
    Failure { status: u16 },
}

#[derive(Debug)]
enum RegistryDownloadError {
    Transport(String),
    HttpStatus { status: u16, url: String },
    LocalIo(String),
}

impl RegistryDownloadError {
    fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::Transport(_) | Self::HttpStatus { status: 404, .. }
        )
    }
}

impl fmt::Display for RegistryDownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(message) | Self::LocalIo(message) => formatter.write_str(message),
            Self::HttpStatus { status, url } => {
                formatter.write_str(&transport_error(url, &ureq::Error::StatusCode(*status)))
            }
        }
    }
}

trait RegistryHttp {
    fn get(&self, request: RegistryHttpRequest<'_>) -> Result<HttpResponse, String>;

    #[cfg(any(test, feature = "test-utils"))]
    fn fixture_signer_identity(&self) -> Option<signing::VerifiedSignerIdentity> {
        None
    }

    fn download_into(
        &self,
        url: &RegistryResourceUrl,
        out: &mut StagedArtifact<'_>,
    ) -> Result<(), RegistryDownloadError> {
        let raw_url = url.as_str();
        let body = match self
            .get(RegistryHttpRequest::Resource(url))
            .map_err(RegistryDownloadError::Transport)?
        {
            HttpResponse::Success { body } => body,
            HttpResponse::Failure { status } => {
                return Err(RegistryDownloadError::HttpStatus {
                    status,
                    url: raw_url.to_string(),
                });
            }
        };
        out.write_all(&body).map_err(|error| {
            RegistryDownloadError::LocalIo(format!("Failed to write downloaded file: {error}"))
        })?;
        Ok(())
    }
}

/// In-memory registry transport used by cross-crate integration tests. It is
/// feature-gated so production callers cannot accidentally bypass the HTTPS
/// transport, while still exercising the complete resolver and verifier.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Clone, Default)]
pub struct FixtureRegistryHttp {
    responses: HashMap<String, FixtureRegistryResponse>,
    downloads: HashMap<String, Vec<u8>>,
    requested: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    signer_identity: Option<signing::VerifiedSignerIdentity>,
}

#[cfg(any(test, feature = "test-utils"))]
#[derive(Clone)]
enum FixtureRegistryResponse {
    Body { status: u16, body: Vec<u8> },
    TransportError(String),
}

#[cfg(any(test, feature = "test-utils"))]
impl FixtureRegistryHttp {
    /// Override the identity extracted from an otherwise genuinely verified
    /// fixture bundle. This keeps cross-crate install tests small: they can use
    /// the conformance artifact and bundle while exercising official-signer
    /// trust-record behavior without checking a production provider WASM into
    /// this repository.
    #[allow(clippy::too_many_arguments)]
    pub fn verified_signer_identity(
        mut self,
        certificate_san: &str,
        oidc_issuer: &str,
        repository_owner_id: &str,
        repository_id: &str,
        source_ref: &str,
        workflow: &str,
        repository_digest: Option<&str>,
    ) -> Self {
        self.signer_identity = Some(signing::VerifiedSignerIdentity::for_test(
            certificate_san,
            oidc_issuer,
            repository_owner_id,
            repository_id,
            source_ref,
            workflow,
            repository_digest,
        ));
        self
    }

    pub fn json(mut self, url: &str, body: impl AsRef<[u8]>) -> Self {
        self.responses.insert(
            url.to_string(),
            FixtureRegistryResponse::Body {
                status: 200,
                body: body.as_ref().to_vec(),
            },
        );
        self
    }

    pub fn response(mut self, url: &str, status: u16, body: impl AsRef<[u8]>) -> Self {
        self.downloads.remove(url);
        self.responses.insert(
            url.to_string(),
            FixtureRegistryResponse::Body {
                status,
                body: body.as_ref().to_vec(),
            },
        );
        self
    }

    pub fn transport_error(mut self, url: &str, error: impl Into<String>) -> Self {
        self.downloads.remove(url);
        self.responses.insert(
            url.to_string(),
            FixtureRegistryResponse::TransportError(error.into()),
        );
        self
    }

    pub fn downloadable_bytes(mut self, url: &str, body: impl Into<Vec<u8>>) -> Self {
        self.downloads.insert(url.to_string(), body.into());
        self
    }

    pub fn requested_urls(&self) -> Vec<String> {
        self.requested.lock().unwrap().clone()
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl RegistryHttp for FixtureRegistryHttp {
    fn fixture_signer_identity(&self) -> Option<signing::VerifiedSignerIdentity> {
        self.signer_identity.clone()
    }

    fn get(&self, request: RegistryHttpRequest<'_>) -> Result<HttpResponse, String> {
        let url = request.url();
        self.requested.lock().unwrap().push(url.to_string());
        match self.responses.get(url) {
            Some(FixtureRegistryResponse::Body { status, body }) => {
                if (200..300).contains(status) {
                    Ok(HttpResponse::Success { body: body.clone() })
                } else {
                    Ok(HttpResponse::Failure { status: *status })
                }
            }
            Some(FixtureRegistryResponse::TransportError(error)) => Err(error.clone()),
            None => Err(format!("unexpected fixture registry URL: {url}")),
        }
    }

    fn download_into(
        &self,
        url: &RegistryResourceUrl,
        out: &mut StagedArtifact<'_>,
    ) -> Result<(), RegistryDownloadError> {
        let url = url.as_str();
        self.requested.lock().unwrap().push(url.to_string());
        let body = match self.downloads.get(url) {
            Some(body) => body,
            None => match self.responses.get(url) {
                Some(FixtureRegistryResponse::Body { status, body })
                    if (200..300).contains(status) =>
                {
                    body
                }
                Some(FixtureRegistryResponse::Body { status, .. }) => {
                    return Err(RegistryDownloadError::HttpStatus {
                        status: *status,
                        url: url.to_string(),
                    });
                }
                Some(FixtureRegistryResponse::TransportError(error)) => {
                    return Err(RegistryDownloadError::Transport(error.clone()));
                }
                None => {
                    return Err(RegistryDownloadError::Transport(format!(
                        "unexpected fixture registry download URL: {url}"
                    )));
                }
            },
        };
        out.write_all(body).map_err(|error| {
            RegistryDownloadError::LocalIo(format!("Failed to write downloaded file: {error}"))
        })
    }
}

#[derive(Default)]
struct UreqRegistryHttp {
    #[cfg(test)]
    agent: Option<ProviderAgent>,
}

impl UreqRegistryHttp {
    #[cfg(test)]
    fn with_agent(agent: ProviderAgent) -> Self {
        Self { agent: Some(agent) }
    }

    fn request_agent(&self, request: RegistryHttpRequest<'_>) -> ProviderAgent {
        #[cfg(test)]
        if let Some(agent) = &self.agent {
            return agent.clone();
        }
        Self::agent(request)
    }

    fn agent(request: RegistryHttpRequest<'_>) -> ProviderAgent {
        match request {
            RegistryHttpRequest::Discovery(_) => provider_agent(|config| config.max_redirects(0)),
            RegistryHttpRequest::Resource(_) => provider_agent(|config| config.https_only(true)),
        }
    }
}

impl RegistryHttp for UreqRegistryHttp {
    fn get(&self, request: RegistryHttpRequest<'_>) -> Result<HttpResponse, String> {
        let url = request.url();
        let response = self.request_agent(request).get(url).call();
        let response = match response {
            Ok(response) => response,
            Err(ureq::Error::StatusCode(status)) => {
                return Ok(HttpResponse::Failure { status });
            }
            Err(error) => return Err(transport_error(url, &error)),
        };
        let status = response.status().into();
        if !(200..300).contains(&status) {
            return Ok(HttpResponse::Failure { status });
        }
        let body = response
            .into_body()
            .read_to_vec()
            .map_err(|error| transport_error(url, &error))?;
        Ok(HttpResponse::Success { body })
    }

    fn download_into(
        &self,
        url: &RegistryResourceUrl,
        out: &mut StagedArtifact<'_>,
    ) -> Result<(), RegistryDownloadError> {
        let request = RegistryHttpRequest::Resource(url);
        let url = url.as_str();
        let response = match self.request_agent(request).get(url).call() {
            Ok(response) => response,
            Err(ureq::Error::StatusCode(status)) => {
                return Err(RegistryDownloadError::HttpStatus {
                    status,
                    url: url.to_string(),
                });
            }
            Err(error) => {
                return Err(RegistryDownloadError::Transport(transport_error(
                    url, &error,
                )));
            }
        };

        let status = response.status().into();
        if status != 200 {
            return Err(RegistryDownloadError::HttpStatus {
                status,
                url: url.to_string(),
            });
        }

        let mut reader = response.into_body().into_reader();
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|error| RegistryDownloadError::Transport(transport_error(url, &error)))?;
            if read == 0 {
                break;
            }
            out.write_all(&buffer[..read]).map_err(|error| {
                RegistryDownloadError::LocalIo(format!("Failed to write downloaded file: {error}"))
            })?;
        }

        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct DiscoveryDocument {
    #[serde(rename = "providers.v1")]
    providers_v1: String,
}

#[derive(Debug, Deserialize)]
struct RegistryVersions {
    sequence: Option<u64>,
    valid_until: Option<String>,
    versions: Vec<RegistryVersion>,
}

#[derive(Debug, Deserialize)]
struct RegistryVersion {
    version: String,
    #[serde(default)]
    yanked: bool,
}

mod registry_listing_validation {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum RegistrySequenceTransition {
        Unchanged,
        Advanced { previous: u64, current: u64 },
        Established(u64),
        StillUnestablished,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RegistrySequenceNoticeKind {
        Established(u64),
        StillUnestablished,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct RegistrySequenceNotice {
        source_key: String,
        kind: RegistrySequenceNoticeKind,
    }

    impl fmt::Display for RegistrySequenceNotice {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.kind {
                RegistrySequenceNoticeKind::Established(sequence) => write!(
                    formatter,
                    "carina: established registry sequence anchor for {}: {sequence}",
                    self.source_key
                ),
                RegistrySequenceNoticeKind::StillUnestablished => write!(
                    formatter,
                    "carina: registry listing for {} has no sequence; no reference point established",
                    self.source_key
                ),
            }
        }
    }

    impl RegistrySequenceTransition {
        fn into_notice(self, source_key: &RemoteSourceKey) -> Option<RegistrySequenceNotice> {
            let kind = match self {
                Self::Unchanged | Self::Advanced { .. } => None,
                Self::Established(sequence) => {
                    Some(RegistrySequenceNoticeKind::Established(sequence))
                }
                Self::StillUnestablished => Some(RegistrySequenceNoticeKind::StillUnestablished),
            }?;
            Some(RegistrySequenceNotice {
                source_key: source_key.to_string(),
                kind,
            })
        }
    }

    /// The sequence from a listing that passed every listing-level check.
    /// Only this proof can establish the anchor written by a successful pin.
    #[derive(Debug)]
    pub(super) struct ValidatedRegistrySequence {
        sequence: RegistrySequence,
        transition: RegistrySequenceTransition,
    }

    impl ValidatedRegistrySequence {
        pub(super) fn into_anchor_and_notice(
            self,
            source_key: &RemoteSourceKey,
        ) -> (RegistrySequenceAnchor, Option<RegistrySequenceNotice>) {
            let anchor = match self.sequence {
                RegistrySequence::Absent => RegistrySequenceAnchor::Unestablished,
                RegistrySequence::Present(sequence) => {
                    RegistrySequenceAnchor::Established(sequence)
                }
            };
            (anchor, self.transition.into_notice(source_key))
        }
    }

    /// Listing observations that can only be constructed after every listing
    /// check has accepted the response.
    #[derive(Debug)]
    pub(super) struct ValidatedRegistryListing {
        observations: Option<RegistryRatchets>,
        sequence: ValidatedRegistrySequence,
    }

    impl ValidatedRegistryListing {
        pub(super) fn validate(
            source: &RegistrySource,
            versions: &RegistryVersions,
            locked: &RegistryRatchets,
            previous_sequence_state: RegistrySequencePreviousState,
            project_dir: &ResolvedPath,
        ) -> Result<Self, String> {
            enum SequenceValidation {
                Accepted(RegistrySequenceTransition),
                Refused(RegistryRefusals),
            }

            let source_key = source.source_key();
            let target =
                ProviderRefusalTarget::new(source_key.as_str(), project_dir.source_label());
            let valid_until_present = versions.valid_until.is_some();

            let sequence_validation = match (previous_sequence_state, versions.sequence) {
                (
                    RegistrySequencePreviousState::FirstContact
                    | RegistrySequencePreviousState::ResetPending,
                    None,
                ) => SequenceValidation::Accepted(RegistrySequenceTransition::StillUnestablished),
                (RegistrySequencePreviousState::Unestablished, None) => {
                    SequenceValidation::Accepted(RegistrySequenceTransition::Unchanged)
                }
                (
                    RegistrySequencePreviousState::FirstContact
                    | RegistrySequencePreviousState::Unestablished
                    | RegistrySequencePreviousState::ResetPending,
                    Some(current),
                ) => SequenceValidation::Accepted(RegistrySequenceTransition::Established(current)),
                (RegistrySequencePreviousState::Established(_previous), None) => {
                    SequenceValidation::Refused(RegistryRefusals::new(
                        RegistryRefusal::SequenceFieldDisappeared {
                            target: target.clone(),
                        },
                    ))
                }
                (RegistrySequencePreviousState::Established(previous), Some(current))
                    if current < previous =>
                {
                    SequenceValidation::Refused(RegistryRefusals::new(
                        RegistryRefusal::SequenceRollback {
                            previous,
                            current,
                            target: target.clone(),
                        },
                    ))
                }
                (RegistrySequencePreviousState::Established(previous), Some(current))
                    if current.saturating_sub(previous) > MAX_SEQUENCE_FAST_FORWARD =>
                {
                    SequenceValidation::Refused(RegistryRefusals::new(
                        RegistryRefusal::SequenceFastForward {
                            anchor: previous,
                            current,
                            target: target.clone(),
                        },
                    ))
                }
                (RegistrySequencePreviousState::Established(previous), Some(current))
                    if current == previous =>
                {
                    SequenceValidation::Accepted(RegistrySequenceTransition::Unchanged)
                }
                (RegistrySequencePreviousState::Established(previous), Some(current)) => {
                    SequenceValidation::Accepted(RegistrySequenceTransition::Advanced {
                        previous,
                        current,
                    })
                }
            };
            let mut refusals = None;
            let stripped_versions = locked.yanked_versions.stripped_from(&versions.versions);
            if !stripped_versions.is_empty() {
                RegistryRefusals::insert(
                    &mut refusals,
                    RegistryRefusal::YankedFlagDisappeared {
                        versions: stripped_versions,
                        target: target.clone(),
                    },
                );
            }
            if locked.valid_until_present && !valid_until_present {
                RegistryRefusals::insert(
                    &mut refusals,
                    RegistryRefusal::ValidUntilFieldDisappeared { target },
                );
            }
            let sequence_transition = match (sequence_validation, refusals) {
                (SequenceValidation::Accepted(transition), None) => transition,
                (SequenceValidation::Accepted(_), Some(refusals))
                | (SequenceValidation::Refused(refusals), None) => {
                    return Err(refusals.to_string());
                }
                (SequenceValidation::Refused(mut sequence_refusals), Some(refusals)) => {
                    sequence_refusals.rest.push(refusals.first);
                    sequence_refusals.rest.extend(refusals.rest);
                    return Err(sequence_refusals.to_string());
                }
            };

            let valid_until = versions
                .valid_until
                .as_deref()
                .map(|raw_valid_until| {
                    OffsetDateTime::parse(raw_valid_until, &Rfc3339)
                        .map_err(|error| format!("Invalid registry valid_until timestamp: {error}"))
                })
                .transpose()?;
            if valid_until.is_some_and(|valid_until| valid_until < OffsetDateTime::now_utc()) {
                return Err(format!(
                    "registry versions listing valid_until is expired for {}/{}",
                    source.namespace(),
                    source.name()
                ));
            }

            let sequence = versions
                .sequence
                .map(RegistrySequence::Present)
                .unwrap_or(RegistrySequence::Absent);
            let yanked_versions =
                YankedRegistryVersions::default().with_observed(&versions.versions);
            let has_observations =
                versions.sequence.is_some() || valid_until_present || !yanked_versions.is_empty();
            let observations = has_observations.then_some(RegistryRatchets {
                sequence: sequence.clone(),
                valid_until_present,
                yanked_versions,
                signature: RegistrySignatureProtection::NotRequired,
                transparency_log_present: false,
            });
            Ok(Self {
                observations,
                sequence: ValidatedRegistrySequence {
                    sequence,
                    transition: sequence_transition,
                },
            })
        }

        pub(super) fn into_parts(self) -> (Option<RegistryRatchets>, ValidatedRegistrySequence) {
            (self.observations, self.sequence)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn source() -> RegistrySource {
            let ProviderSource::Remote(RemoteSource::Registry(source)) =
                "carina-rs/aws".parse::<ProviderSource>().unwrap()
            else {
                panic!("expected registry source")
            };
            source
        }

        fn validate_sequence(
            previous: RegistrySequencePreviousState,
            sequence: Option<u64>,
        ) -> Result<ValidatedRegistryListing, String> {
            ValidatedRegistryListing::validate(
                &source(),
                &RegistryVersions {
                    sequence,
                    valid_until: None,
                    versions: Vec::new(),
                },
                &RegistryRatchets::default(),
                previous,
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            )
        }

        #[test]
        fn registry_sequence_transition_table_is_exhaustive() {
            for (previous, listing, expected) in [
                (
                    RegistrySequencePreviousState::FirstContact,
                    None,
                    RegistrySequenceTransition::StillUnestablished,
                ),
                (
                    RegistrySequencePreviousState::FirstContact,
                    Some(7),
                    RegistrySequenceTransition::Established(7),
                ),
                (
                    RegistrySequencePreviousState::Unestablished,
                    None,
                    RegistrySequenceTransition::Unchanged,
                ),
                (
                    RegistrySequencePreviousState::Unestablished,
                    Some(7),
                    RegistrySequenceTransition::Established(7),
                ),
                (
                    RegistrySequencePreviousState::ResetPending,
                    None,
                    RegistrySequenceTransition::StillUnestablished,
                ),
                (
                    RegistrySequencePreviousState::ResetPending,
                    Some(7),
                    RegistrySequenceTransition::Established(7),
                ),
                (
                    RegistrySequencePreviousState::Established(7),
                    Some(7),
                    RegistrySequenceTransition::Unchanged,
                ),
                (
                    RegistrySequencePreviousState::Established(5),
                    Some(7),
                    RegistrySequenceTransition::Advanced {
                        previous: 5,
                        current: 7,
                    },
                ),
            ] {
                let transition = validate_sequence(previous, listing)
                    .unwrap()
                    .sequence
                    .transition;
                assert_eq!(transition, expected, "{previous:?} + {listing:?}");
            }

            for (previous, listing, expected_error) in [
                (
                    RegistrySequencePreviousState::Established(7),
                    None,
                    "registry sequence field disappeared",
                ),
                (
                    RegistrySequencePreviousState::Established(7),
                    Some(6),
                    "registry sequence rollback",
                ),
                (
                    RegistrySequencePreviousState::Established(7),
                    Some(7 + MAX_SEQUENCE_FAST_FORWARD + 1),
                    "registry sequence fast-forward",
                ),
            ] {
                let error = validate_sequence(previous, listing)
                    .expect_err("the established-anchor transition must be refused");
                assert!(
                    error.contains(expected_error),
                    "{previous:?} + {listing:?}: {error}"
                );
            }
        }

        #[test]
        fn reset_pending_with_sequence_is_announced_once_then_silent() {
            let first = validate_sequence(RegistrySequencePreviousState::ResetPending, Some(7))
                .unwrap()
                .sequence;
            let (anchor, notice) = first.into_anchor_and_notice(&source().source_key());
            assert_eq!(anchor, RegistrySequenceAnchor::Established(7));
            assert_eq!(
                notice.unwrap().to_string(),
                "carina: established registry sequence anchor for carina-rs/aws: 7"
            );

            let second = validate_sequence(anchor.into_previous_state(), Some(7))
                .unwrap()
                .sequence;
            let (anchor, notice) = second.into_anchor_and_notice(&source().source_key());
            assert_eq!(anchor, RegistrySequenceAnchor::Established(7));
            assert!(notice.is_none());
        }

        #[test]
        fn reset_pending_without_sequence_is_announced_once_then_silent() {
            let first = validate_sequence(RegistrySequencePreviousState::ResetPending, None)
                .unwrap()
                .sequence;
            let (anchor, notice) = first.into_anchor_and_notice(&source().source_key());
            assert_eq!(anchor, RegistrySequenceAnchor::Unestablished);
            assert_eq!(
                notice.unwrap().to_string(),
                "carina: registry listing for carina-rs/aws has no sequence; no reference point established"
            );

            let second = validate_sequence(anchor.into_previous_state(), None)
                .unwrap()
                .sequence;
            let (anchor, notice) = second.into_anchor_and_notice(&source().source_key());
            assert_eq!(anchor, RegistrySequenceAnchor::Unestablished);
            assert!(notice.is_none());
        }
    }
}

pub(crate) use registry_listing_validation::RegistrySequenceNotice;
use registry_listing_validation::{ValidatedRegistryListing, ValidatedRegistrySequence};

mod registry_version_candidates {
    use std::collections::HashSet;

    use super::{RegistryVersion, Version};

    /// Parsed registry versions that are structurally safe to select.
    pub(super) struct SelectableRegistryVersions {
        versions: Vec<SelectableRegistryVersion>,
        yanked_versions: Vec<Version>,
    }

    struct SelectableRegistryVersion(Version);

    impl SelectableRegistryVersion {
        fn from_listing(
            entry: &RegistryVersion,
            yanked_version_names: &HashSet<&str>,
        ) -> Option<Self> {
            if entry.yanked || yanked_version_names.contains(entry.version.as_str()) {
                return None;
            }
            Version::parse(&entry.version).ok().map(Self)
        }
    }

    impl SelectableRegistryVersions {
        pub(super) fn from_listing(entries: &[RegistryVersion]) -> Self {
            let yanked_version_names: HashSet<&str> = entries
                .iter()
                .filter(|entry| entry.yanked)
                .map(|entry| entry.version.as_str())
                .collect();
            Self {
                versions: entries
                    .iter()
                    .filter_map(|entry| {
                        SelectableRegistryVersion::from_listing(entry, &yanked_version_names)
                    })
                    .collect(),
                yanked_versions: yanked_version_names
                    .into_iter()
                    .filter_map(|version| Version::parse(version).ok())
                    .collect(),
            }
        }

        pub(super) fn iter(&self) -> impl Iterator<Item = &Version> {
            self.versions.iter().map(|version| &version.0)
        }

        pub(super) fn yanked_matching(
            &self,
            mut predicate: impl FnMut(&Version) -> bool,
        ) -> Vec<String> {
            let mut versions: Vec<Version> = self
                .yanked_versions
                .iter()
                .filter(|version| predicate(version))
                .cloned()
                .collect();
            versions.sort_by(|left, right| right.cmp(left));
            versions.dedup();
            versions
                .into_iter()
                .map(|version| version.to_string())
                .collect()
        }
    }
}

use registry_version_candidates::SelectableRegistryVersions;

#[derive(Debug, Deserialize)]
struct RegistryDownload {
    download_url: String,
    shasum: String,
    #[serde(default, deserialize_with = "deserialize_registry_signature")]
    signature: Option<RegistrySignature>,
    #[serde(default)]
    transparency_log: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RegistryRevisionDownload {
    version: String,
    #[serde(flatten)]
    download: RegistryDownload,
}

#[derive(Debug)]
struct RegistrySignature {
    r#type: String,
    bundle_url: String,
}

#[derive(Deserialize)]
struct RegistrySignatureWire {
    r#type: String,
    #[serde(rename = "certificate_identity")]
    _certificate_identity: String,
    #[serde(rename = "certificate_oidc_issuer")]
    _certificate_oidc_issuer: String,
    bundle_url: String,
}

impl From<RegistrySignatureWire> for RegistrySignature {
    fn from(value: RegistrySignatureWire) -> Self {
        let RegistrySignatureWire {
            r#type,
            _certificate_identity: _,
            _certificate_oidc_issuer: _,
            bundle_url,
        } = value;
        Self { r#type, bundle_url }
    }
}

fn deserialize_registry_signature<'de, D>(
    deserializer: D,
) -> Result<Option<RegistrySignature>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    RegistrySignatureWire::deserialize(deserializer)
        .map(Into::into)
        .map(Some)
        .map_err(|error| {
            serde::de::Error::custom(signing::verification_failure(format!(
                "malformed registry signature block: {error}"
            )))
        })
}

fn canonical_lock_source(source: &str) -> String {
    source
        .parse::<ProviderSource>()
        .map(|source| source.to_string())
        .unwrap_or_else(|_| source.to_string())
}

fn fetch_json<T: for<'de> Deserialize<'de>, H: RegistryHttp>(
    http: &H,
    url: &RegistryResourceUrl,
) -> Result<T, String> {
    let body = match http.get(RegistryHttpRequest::Resource(url))? {
        HttpResponse::Success { body } => body,
        HttpResponse::Failure { status } => {
            return Err(format!(
                "Registry request failed with status {status}: {}",
                url_host(url.as_str())
            ));
        }
    };
    let parsed = serde_json::from_slice(&body).map_err(|e| {
        format!(
            "Failed to parse registry JSON from {}: {e}",
            url_host(url.as_str())
        )
    })?;
    Ok(parsed)
}

fn fetch_discovery_json<T: for<'de> Deserialize<'de>, H: RegistryHttp>(
    http: &H,
    url: &str,
) -> Result<T, String> {
    let body = match http.get(RegistryHttpRequest::Discovery(url))? {
        HttpResponse::Success { body } => body,
        HttpResponse::Failure { status } if (300..400).contains(&status) => {
            return Err(format!(
                "Registry discovery fetch failed: redirect status {status} from {url}"
            ));
        }
        HttpResponse::Failure { status } => {
            return Err(format!(
                "Registry discovery fetch failed with status {status}: {url}"
            ));
        }
    };
    serde_json::from_slice(&body)
        .map_err(|e| format!("Failed to parse registry JSON from {url}: {e}"))
}

fn join_registry_url(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

fn same_consumed_discovery_values(
    left: &RegistryDiscoveryPin,
    right: &RegistryDiscoveryPin,
) -> bool {
    left.consumed_values() == right.consumed_values()
}

fn resolve_registry<H: RegistryHttp>(
    source: &RegistrySource,
    existing_host: Option<&RegistryHostLock>,
    project_dir: &ResolvedPath,
    http: &H,
) -> Result<ResolvedRegistry, String> {
    let existing_discovery = match existing_host {
        Some(host) => Some(host.authorized_discovery().map_err(|_| {
            RegistryRefusal::DiscoveryMigrationAuthorizationRequired {
                target: HostRefusalTarget::new(source.hostname(), project_dir.source_label()),
            }
            .to_string()
        })?),
        None => None,
    };
    let discovery_url = registry_discovery_url(source.hostname())?;
    let discovery: DiscoveryDocument = fetch_discovery_json(http, discovery_url.as_str())?;
    let api_base_url = resolve_api_base_url(&discovery_url, &discovery.providers_v1)?;
    let additional = existing_discovery
        .as_ref()
        .map(AuthorizedRegistryDiscoveryState::additional_values)
        .cloned()
        .unwrap_or_default();
    let discovery_pin = RegistryDiscoveryPin {
        api_base_url,
        additional,
    };
    if let Some(existing_pin) = existing_discovery
        .as_ref()
        .and_then(AuthorizedRegistryDiscoveryState::pin)
        && !same_consumed_discovery_values(existing_pin, &discovery_pin)
    {
        let host = source.hostname();
        return Err(RegistryRefusal::DiscoveryPinMismatch {
            pinned: existing_pin.api_base_url().to_string(),
            resolved: discovery_pin.api_base_url().to_string(),
            target: HostRefusalTarget::new(host, project_dir.source_label()),
        }
        .to_string());
    }
    Ok(ResolvedRegistry {
        hostname: source.hostname().to_string(),
        discovery_pin,
    })
}

fn registry_discovery_url(hostname: &str) -> Result<url::Url, String> {
    let mut discovery_url = url::Url::parse(&format!("https://{hostname}/")).map_err(|error| {
        format!("invalid registry hostname: expected a host with optional port: {error}")
    })?;
    if !discovery_url.username().is_empty()
        || discovery_url.password().is_some()
        || discovery_url.path() != "/"
        || discovery_url.query().is_some()
        || discovery_url.fragment().is_some()
    {
        return Err(
            "invalid registry hostname: expected a host with optional port and no URL components"
                .into(),
        );
    }
    discovery_url.set_path(REGISTRY_DISCOVERY_PATH);
    Ok(discovery_url)
}

fn resolve_api_base_url(discovery_url: &url::Url, providers_v1: &str) -> Result<String, String> {
    let api_base_url = discovery_url.join(providers_v1).map_err(|error| {
        format!("invalid registry discovery providers.v1 reference {providers_v1:?}: {error}")
    })?;
    if !is_absolute_https_url(&api_base_url) {
        return Err(format!(
            "registry discovery providers.v1 must use HTTPS: {providers_v1}"
        ));
    }
    if !api_base_url.username().is_empty() || api_base_url.password().is_some() {
        return Err("registry discovery providers.v1 API base must not contain userinfo".into());
    }
    if api_base_url.origin() != discovery_url.origin() {
        return Err(format!(
            "registry discovery returned cross-origin providers.v1: {providers_v1}"
        ));
    }
    if api_base_url.path() == discovery_url.path() {
        return Err(format!(
            "registry discovery providers.v1 must not resolve to the discovery document: {providers_v1:?}"
        ));
    }
    if api_base_url.query().is_some() || api_base_url.fragment().is_some() {
        return Err(
            "registry discovery providers.v1 API base must not contain a query or fragment".into(),
        );
    }
    Ok(ensure_trailing_slash(api_base_url).into())
}

fn validate_persisted_api_base_url(value: &str) -> Result<(), RegistryDiscoveryPinError> {
    let api_base_url =
        url::Url::parse(value).map_err(|source| RegistryDiscoveryPinError::InvalidApiBaseUrl {
            value: value.into(),
            source: Some(source),
        })?;
    if !is_absolute_https_url(&api_base_url) {
        return Err(RegistryDiscoveryPinError::InvalidApiBaseUrl {
            value: value.into(),
            source: None,
        });
    }
    Ok(())
}

fn is_absolute_https_url(url: &url::Url) -> bool {
    url.scheme() == "https" && url.has_host() && !url.cannot_be_a_base()
}

fn ensure_trailing_slash(mut url: url::Url) -> url::Url {
    if !url.path().ends_with('/') {
        let mut path = url.path().to_owned();
        path.push('/');
        url.set_path(&path);
    }
    url
}

struct RecordedRegistryListing {
    versions: RegistryVersions,
    validated_sequence: ValidatedRegistrySequence,
}

fn fetch_registry_versions<H: RegistryHttp>(
    registry: &ResolvedRegistry,
    source: &RegistrySource,
    source_key: &RemoteSourceKey,
    lock_file: &mut PersistentLockFile<'_, '_>,
    http: &H,
) -> Result<RecordedRegistryListing, String> {
    let url = join_registry_url(
        registry.api_base_url(),
        &format!("/{}/{}/versions", source.namespace(), source.name()),
    );
    let url = parse_registry_resource_url(&url, "registry versions URL")?;
    let versions: RegistryVersions = fetch_json(http, &url)?;
    let validated_sequence =
        lock_file.validate_and_record_registry_listing(source, source_key, &versions)?;
    Ok(RecordedRegistryListing {
        versions,
        validated_sequence,
    })
}

fn select_registry_version(
    versions: &SelectableRegistryVersions,
    provider_name: &str,
    constraint: Option<&VersionConstraint>,
) -> Result<String, String> {
    match constraint {
        Some(constraint) => {
            let mut candidates: Vec<&Version> = versions
                .iter()
                .filter(|version| constraint.req.matches(version))
                .collect();
            candidates.sort_by(|a, b| b.cmp(a));
            candidates
                .into_iter()
                .next()
                .map(|version| version.to_string())
                .ok_or_else(|| {
                    registry_selection_error(
                        format!(
                            "No release of '{}' matches constraint '{}'",
                            provider_name, constraint.raw
                        ),
                        versions.yanked_matching(|version| constraint.req.matches(version)),
                    )
                })
        }
        None => versions
            .iter()
            .max()
            .map(|version| version.to_string())
            .ok_or_else(|| {
                registry_selection_error(
                    format!("No versions found for provider '{provider_name}'"),
                    versions.yanked_matching(|_| true),
                )
            }),
    }
}

fn registry_selection_error(message: String, yanked_versions: Vec<String>) -> String {
    if yanked_versions.is_empty() {
        message
    } else {
        format!(
            "{message}; yanked versions matching this request were skipped: {}",
            yanked_versions.join(", ")
        )
    }
}

fn fetch_registry_download<H: RegistryHttp>(
    registry: &ResolvedRegistry,
    source: &RegistrySource,
    version: &str,
    http: &H,
) -> Result<RegistryDownload, String> {
    let url = join_registry_url(
        registry.api_base_url(),
        &format!(
            "/{}/{}/{version}/download",
            source.namespace(),
            source.name()
        ),
    );
    let url = parse_registry_resource_url(&url, "registry download metadata URL")?;
    let download: RegistryDownload = fetch_json(http, &url)?;
    Ok(download)
}

fn fetch_registry_revision_download<H: RegistryHttp>(
    registry: &ResolvedRegistry,
    source: &RegistrySource,
    revision: &str,
    http: &H,
) -> Result<RegistryRevisionDownload, String> {
    let mut url = url::Url::parse(registry.api_base_url())
        .map_err(|error| format!("Invalid registry API base URL: {error}"))?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| "registry API base URL cannot accept path segments".to_string())?;
        segments.pop_if_empty();
        segments.extend([
            source.namespace(),
            source.name(),
            "revisions",
            revision,
            "download",
        ]);
    }
    let url = parse_registry_resource_url(url.as_str(), "registry revision download metadata URL")?;
    fetch_json(http, &url)
}

fn branch_build_matches(version: &Version, branch: &str) -> bool {
    if !is_zero_prerelease(version) {
        return false;
    }

    let mut version_identifiers = version.pre.as_str().split('.');
    for branch_identifier in branch.split('.') {
        if branch_identifier.is_empty() || version_identifiers.next() != Some(branch_identifier) {
            return false;
        }
    }

    version_identifiers.next().is_some_and(is_numeric)
}

fn is_zero_prerelease(version: &Version) -> bool {
    version.major == 0 && version.minor == 0 && version.patch == 0 && !version.pre.is_empty()
}

fn is_numeric(identifier: &str) -> bool {
    !identifier.is_empty() && identifier.bytes().all(|byte| byte.is_ascii_digit())
}

fn eligible_commit_sha(revision: &str) -> bool {
    revision.len() >= 7 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn listed_stable_release_for_tag<'a>(
    revision: &str,
    listing: &'a RegistryVersions,
) -> Option<&'a str> {
    let version = revision.strip_prefix('v')?;
    let parsed = Version::parse(version).ok()?;
    if !parsed.pre.is_empty() {
        return None;
    }
    listing
        .versions
        .iter()
        .find(|entry| entry.version == version)
        .map(|entry| entry.version.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegistryRevisionSelection {
    Locked,
    Resolved,
}

fn bind_registry_revision_with_selection(
    revision: &str,
    version: &ListedVersion,
    listing: &RegistryVersions,
    identity: Option<&signing::VerifiedSignerIdentity>,
    selection: RegistryRevisionSelection,
) -> Result<(), String> {
    if let Some(identity) = identity {
        let branch_matches = branch_build_matches(&version.parsed, revision)
            && identity.source_ref() == format!("refs/heads/{revision}");
        let release_version = listed_stable_release_for_tag(revision, listing);
        let tag_matches = identity.source_ref() == format!("refs/tags/{revision}")
            && release_version.is_none_or(|release| release == version.raw);
        let sha_matches = eligible_commit_sha(revision)
            && identity.repository_digest().is_some_and(|digest| {
                digest
                    .get(..revision.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(revision))
            });
        if branch_matches || tag_matches || sha_matches {
            return Ok(());
        }
        return Err(format!(
            "verified certificate does not bind registry revision {revision:?} to version {}",
            version.raw
        ));
    }

    if eligible_commit_sha(revision) {
        return Err(format!(
            "unsigned registry revision {revision:?} looks like a commit SHA and cannot be bound without a certificate"
        ));
    }
    let branch_shaped_version = branch_build_matches(&version.parsed, revision);
    if branch_shaped_version {
        if selection == RegistryRevisionSelection::Locked {
            return Ok(());
        }
        let highest = listing
            .versions
            .iter()
            .filter(|entry| !entry.yanked)
            .filter_map(|entry| {
                let parsed = Version::parse(&entry.version).ok()?;
                branch_build_matches(&parsed, revision).then_some((parsed, &entry.version))
            })
            .max_by(|(left, _), (right, _)| left.cmp(right))
            .map(|(_, raw)| raw.as_str());
        if highest == Some(version.raw.as_str()) {
            return Ok(());
        }
        return Err(format!(
            "unsigned registry branch revision {revision:?} did not return its highest listed build"
        ));
    }
    if let Some(release) = listed_stable_release_for_tag(revision, listing) {
        if release == version.raw {
            return Ok(());
        }
    } else {
        // With no certificate, a non-release tag has no certificate-derived
        // constraint beyond the already-enforced non-yanked listing membership.
        return Ok(());
    }
    Err(format!(
        "unsigned registry revision {revision:?} does not bind to returned version {}",
        version.raw
    ))
}

#[cfg(test)]
fn bind_registry_revision(
    revision: &str,
    version: &ListedVersion,
    listing: &RegistryVersions,
    identity: Option<&signing::VerifiedSignerIdentity>,
) -> Result<(), String> {
    bind_registry_revision_with_selection(
        revision,
        version,
        listing,
        identity,
        RegistryRevisionSelection::Resolved,
    )
}

/// Resolve the global cache path for a WASM provider.
fn global_cache_path_wasm(
    user_dirs: &carina_core::UserDirs,
    source: &RemoteSourceKey,
    version: &str,
) -> Option<GlobalArtifactPath> {
    global_cache_artifact_path(
        user_dirs,
        PathBuf::from(source.as_str())
            .join(version)
            .join(format!("{}.wasm", source.artifact_name())),
    )
}

fn global_cache_path_github_release(
    user_dirs: &carina_core::UserDirs,
    source: &RemoteSourceKey,
    version: &Version,
) -> Option<GlobalArtifactPath> {
    global_cache_path_wasm(user_dirs, source, &version.to_string())
}

/// Resolve the cache path for a WASM provider component.
pub fn cache_path_wasm(
    base_dir: &ResolvedPath,
    source: &RemoteSourceKey,
    version: &str,
) -> WasmArtifactPath {
    let child = Path::new(".carina")
        .join("providers")
        .join(source.as_str())
        .join(version)
        .join(format!("{}.wasm", source.artifact_name()));
    WasmArtifactPath::in_project_cache(base_dir, &child)
}

pub(crate) fn cache_path_github_release(
    base_dir: &ResolvedPath,
    source: &RemoteSourceKey,
    version: &Version,
) -> WasmArtifactPath {
    cache_path_wasm(base_dir, source, &version.to_string())
}

/// Compute SHA256 hex digest of a file.
pub fn sha256_file(path: &ResolvedPath) -> io::Result<String> {
    Ok(sha256_digest_hex(&sha256_file_digest(path)?))
}

fn sha256_file_digest(path: &ResolvedPath) -> io::Result<Sha256> {
    sha256_reader_digest(path.open_read()?)
}

fn sha256_reader_digest(mut file: impl Read) -> io::Result<Sha256> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 8192];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher)
}

fn sha256_digest_hex(digest: &Sha256) -> String {
    format!("{:x}", digest.clone().finalize())
}

fn hash_and_check(
    permit: &CacheReusePermit,
    wasm_path: &ResolvedPath,
    context: &str,
    project_dir: &ResolvedPath,
) -> Result<Sha256, String> {
    let file = wasm_path
        .open_read()
        .map_err(|error| format!("Failed to hash WASM binary: {error}"))?;
    hash_and_check_reader(
        file,
        permit.sha256(),
        context,
        project_dir,
        RegistryHashCheck::Cached,
    )
}

enum RegistryHashCheck {
    Cached,
    Staged(PublishedVersionIntent),
}

fn hash_and_check_reader(
    file: impl Read,
    expected_shasum: &str,
    context: &str,
    project_dir: &ResolvedPath,
    check: RegistryHashCheck,
) -> Result<Sha256, String> {
    let artifact_digest = sha256_reader_digest(file)
        .map_err(|error| format!("Failed to hash WASM binary: {error}"))?;
    let actual_hash = sha256_digest_hex(&artifact_digest);
    if actual_hash != expected_shasum {
        let init = ProjectCommand::for_display_path("init", project_dir.display());
        let remedy = match check {
            RegistryHashCheck::Cached => format!("Re-run `{init}` to re-download."),
            RegistryHashCheck::Staged(intent) => format!(
                "The downloaded file was not installed. Re-run `{init}` in case the transfer was damaged. If it happens again, the artifact at the origin was replaced. {}",
                intent.replacement_remedy(ProjectCommand::for_display_path(
                    "init --upgrade",
                    project_dir.display(),
                )),
            ),
        };
        return Err(format!(
            "SHA256 mismatch for {context}. Expected registry shasum {expected_shasum}, got {actual_hash}. {remedy}"
        ));
    }
    Ok(artifact_digest)
}

enum RegistryArtifactState<'a> {
    Cached {
        install_lock: &'a ProviderInstallLock,
        path: WasmArtifactPath,
        permit: CacheReusePermit,
    },
    Staged {
        artifact: StagedArtifact<'a>,
        path: WasmArtifactPath,
    },
}

struct VerifiedRegistryArtifact<'a> {
    state: RegistryArtifactState<'a>,
    digest: Sha256,
}

impl fmt::Debug for VerifiedRegistryArtifact<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (state, path) = match &self.state {
            RegistryArtifactState::Cached { path, .. } => ("cached", path),
            RegistryArtifactState::Staged { path, .. } => ("staged", path),
        };
        formatter
            .debug_struct("VerifiedRegistryArtifact")
            .field("state", &state)
            .field("path", &path)
            .field("digest", &sha256_digest_hex(&self.digest))
            .finish()
    }
}

impl VerifiedRegistryArtifact<'_> {
    fn digest(&self) -> Sha256 {
        self.digest.clone()
    }

    fn is_origin_download(&self) -> bool {
        matches!(&self.state, RegistryArtifactState::Staged { .. })
    }

    fn remove_if_cached(self) {
        if let RegistryArtifactState::Cached {
            install_lock, path, ..
        } = self.state
        {
            let _ = install_lock.remove_project_artifact(&path);
        }
    }

    fn publish(
        self,
        lock_entry: &LockEntry,
        name: &str,
    ) -> Result<VerifiedArtifact, VerifiedArtifactError> {
        match self.state {
            RegistryArtifactState::Cached {
                install_lock,
                permit,
                ..
            } => VerifiedArtifact::from_cache(&permit, lock_entry, name, install_lock),
            RegistryArtifactState::Staged { artifact, .. } => {
                crate::verified_artifact::publish_cached(artifact, lock_entry, name)
            }
        }
    }
}

enum RegistryArtifactError {
    Unavailable(String),
    Invalid(String),
}

impl fmt::Display for RegistryArtifactError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(message) | Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

struct RegistryArtifactRequest<'lock, 'request> {
    user_dirs: &'request UserDirs,
    install_lock: &'lock ProviderInstallLock,
    source: &'request RemoteSourceKey,
    version: &'request str,
    download_url: &'request RegistryResourceUrl,
    expected_shasum: &'request str,
    context: &'request str,
    intent: PublishedVersionIntent,
}

fn obtain_registry_artifact<'lock, H: RegistryHttp>(
    request: RegistryArtifactRequest<'lock, '_>,
    http: &H,
) -> Result<VerifiedRegistryArtifact<'lock>, RegistryArtifactError> {
    let RegistryArtifactRequest {
        user_dirs,
        install_lock,
        source,
        version,
        download_url,
        expected_shasum,
        context,
        intent,
    } = request;
    let project_dir = install_lock.project_dir();
    let path = cache_path_wasm(project_dir, source, version);
    let io_path = install_lock
        .project_artifact(&path)
        .map_err(|error| RegistryArtifactError::Invalid(error.to_string()))?;
    let (state, digest) = if io_path.exists()
        && let Some(permit) = CacheReusePermit::check(user_dirs, expected_shasum, source)
    {
        match hash_and_check(&permit, &io_path, &format!("cached {context}"), project_dir) {
            Ok(digest) => (
                RegistryArtifactState::Cached {
                    install_lock,
                    path,
                    permit,
                },
                digest,
            ),
            Err(error) => {
                let _ = install_lock.remove_project_artifact(&path);
                return Err(RegistryArtifactError::Invalid(error));
            }
        }
    } else {
        let mut staged = StagedArtifact::for_project(install_lock, &path).map_err(|error| {
            RegistryArtifactError::Invalid(format!(
                "Failed to stage provider artifact {}: {error}",
                path.display()
            ))
        })?;
        if let Err(error) = http.download_into(download_url, &mut staged) {
            let message = error.to_string();
            return Err(if error.is_unavailable() {
                RegistryArtifactError::Unavailable(message)
            } else {
                RegistryArtifactError::Invalid(message)
            });
        }
        let digest = hash_and_check_reader(
            std::io::Cursor::new(staged.read_bytes().map_err(|error| {
                RegistryArtifactError::Invalid(format!(
                    "Failed to read staged WASM binary: {error}"
                ))
            })?),
            expected_shasum,
            context,
            project_dir,
            RegistryHashCheck::Staged(intent),
        )
        .map_err(RegistryArtifactError::Invalid)?;
        (
            RegistryArtifactState::Staged {
                artifact: staged,
                path,
            },
            digest,
        )
    };
    Ok(VerifiedRegistryArtifact { state, digest })
}

fn verify_and_decide_signer<H: RegistryHttp>(
    artifact_digest: Sha256,
    bundle: &[u8],
    expected_signer: &SignerPinState,
    version: &ListedVersion,
    source: &str,
    project_dir: &ResolvedPath,
    http: &H,
) -> Result<(signing::VerifiedSignerIdentity, SignerAcceptance), String> {
    let identity = signing::verify_artifact(artifact_digest, bundle)?;
    #[cfg(any(test, feature = "test-utils"))]
    let identity = http.fixture_signer_identity().unwrap_or(identity);
    #[cfg(not(any(test, feature = "test-utils")))]
    let _ = http;
    let acceptance = decide_signer(expected_signer, &identity, version).map_err(|error| {
        RegistryRefusal::from_signer_rejection(error, source, project_dir).to_string()
    })?;
    Ok((identity, acceptance))
}

fn record_verified_github_release_pin(
    lock_file: &mut LockFile,
    artifact: &VerifiedArtifact,
    source: &GithubSource,
    pin: GithubReleaseArtifactPin,
    resolved: &ResolvedGithubRelease,
    name: &str,
) {
    lock_file.upsert(LockEntry {
        name: name.to_string(),
        kind: LockEntryKind::GithubRelease {
            source: source.clone(),
            version: resolved.version().clone(),
            tag: resolved.tag().clone(),
            asset_id: resolved.asset_id(),
            constraint: pin.constraint,
        },
        sha256: artifact.sha256().to_string(),
        registry: None,
    });
}

struct VerifiedRegistryLockPin {
    existing_constraint: Option<String>,
    expected_signer: Option<SignerPinState>,
}

struct ResolvedPublishedArtifact<'a> {
    source_key: &'a RemoteSourceKey,
    version: &'a str,
    shasum: &'a str,
    intent: PublishedVersionIntent,
}

fn verify_registry_lock_pin(
    lock_file: &mut PersistentLockFile<'_, '_>,
    artifact: ResolvedPublishedArtifact<'_>,
    registry: &ResolvedRegistry,
    signature: Option<&RegistrySignature>,
    transparency_log_present: bool,
) -> Result<VerifiedRegistryLockPin, String> {
    let ResolvedPublishedArtifact {
        source_key,
        version,
        shasum: expected_shasum,
        intent,
    } = artifact;
    let project_dir = lock_file.install_lock().project_dir().clone();
    let current_lock = lock_file.lock_file();
    let entry = current_lock.find_by_source_key(source_key);
    let existing_constraint = entry.and_then(|entry| match &entry.kind {
        LockEntryKind::Version {
            source: _,
            version: _,
            constraint,
        } => constraint.clone(),
        LockEntryKind::GithubRelease {
            source: _,
            version: _,
            tag: _,
            asset_id: _,
            constraint: _,
        }
        | LockEntryKind::Revision {
            source: _,
            revision: _,
            resolved_sha: _,
            artifact_id: _,
        }
        | LockEntryKind::RegistryRevision {
            source: _,
            revision: _,
            version: _,
        }
        | LockEntryKind::File { .. } => None,
    });
    if let Some(entry) = entry
        && entry.kind.resolved_version().as_deref() == Some(version)
        && entry.sha256 != expected_shasum
    {
        return Err(RegistryRefusal::ShasumPinMismatch {
            version: version.to_string(),
            locked: entry.sha256.clone(),
            resolved: expected_shasum.to_string(),
            intent,
            target: ProviderRefusalTarget::new(source_key.as_str(), project_dir.source_label()),
        }
        .to_string());
    }
    let locked_registry = entry.and_then(|entry| entry.registry.as_ref());
    if let Some(locked_registry) = locked_registry
        && locked_registry.resolved_hostname() != registry.hostname
    {
        return Err(RegistryRefusal::HostnamePinMismatch {
            locked: locked_registry.resolved_hostname().to_string(),
            resolved: registry.hostname.clone(),
            target: ProviderRefusalTarget::new(source_key.as_str(), project_dir.source_label()),
        }
        .to_string());
    }
    let ratchets = current_lock
        .known_registry_ratchets(source_key.as_str())
        .map_err(|error| error.to_string())?;
    if ratchets.signature.is_required() && signature.is_none() {
        return Err(RegistryRefusal::SignatureFieldDisappeared {
            target: ProviderRefusalTarget::new(source_key.as_str(), project_dir.source_label()),
        }
        .to_string());
    }
    let expected_signer = signature.map(|_| {
        ratchets
            .signature
            .pin_state()
            .cloned()
            .unwrap_or(SignerPinState::Unpinned)
    });
    if ratchets.transparency_log_present && !transparency_log_present {
        return Err(RegistryRefusal::TransparencyLogFieldDisappeared {
            target: ProviderRefusalTarget::new(source_key.as_str(), project_dir.source_label()),
        }
        .to_string());
    }
    // Lock-pin validation is the presence observation's acceptance gate.
    // Persist both independent presence ratchets before later signature-type
    // and artifact checks; a failed signature must never make a later
    // unsigned response acceptable.
    lock_file.record_registry_signature_presence(source_key, signature.is_some())?;
    lock_file.record_registry_transparency_log_presence(source_key, transparency_log_present)?;
    Ok(VerifiedRegistryLockPin {
        existing_constraint,
        expected_signer,
    })
}

fn fetch_signature_bundle<H: RegistryHttp>(
    signature: &RegistrySignature,
    http: &H,
) -> Result<Vec<u8>, String> {
    let bundle_url = parse_registry_resource_url(&signature.bundle_url, "signature bundle URL")
        .map_err(signing::verification_failure)?;
    let response = http
        .get(RegistryHttpRequest::Resource(&bundle_url))
        .map_err(|error| {
        format!(
            "cannot fetch the signature bundle from {} ({error}); signature verification cannot proceed and has no override",
            url_host(&signature.bundle_url)
        )
    })?;
    let body = match response {
        HttpResponse::Success { body } => body,
        HttpResponse::Failure { status } => {
            return Err(format!(
                "cannot fetch the signature bundle from {} (HTTP {status}); signature verification cannot proceed and has no override",
                url_host(&signature.bundle_url)
            ));
        }
    };
    if body.len() > MAX_SIGNATURE_BUNDLE_BYTES {
        return Err(signing::verification_failure(format!(
            "signature bundle from {} is {} bytes, exceeding the {MAX_SIGNATURE_BUNDLE_BYTES}-byte limit",
            url_host(&signature.bundle_url),
            body.len()
        )));
    }
    Ok(body)
}

fn resolve_registry_provider_with_http<H: RegistryHttp>(
    user_dirs: &UserDirs,
    source: &RegistrySource,
    source_key: &RemoteSourceKey,
    version: &str,
    name: &str,
    lock_file: &mut GuardedLockFile<'_>,
    http: &H,
) -> Result<VerifiedArtifact, String> {
    let install_lock = lock_file.install_lock();
    let project_dir = install_lock.project_dir();
    let existing_host = lock_file.registry_host_lock(source.hostname()).cloned();
    let registry = resolve_registry(source, existing_host.as_ref(), project_dir, http)?;
    let mut persistent_lock = PersistentLockFile::new(lock_file);
    let RecordedRegistryListing {
        versions,
        validated_sequence,
    } = fetch_registry_versions(&registry, source, source_key, &mut persistent_lock, http)?;
    let listed_version = require_listed_registry_version(
        &versions,
        version,
        source_key.as_str(),
        persistent_lock
            .lock_file()
            .find_by_source_key_and_version(source_key, version)
            .is_some(),
    )?;
    let download = fetch_registry_download(&registry, source, version, http)?;
    accept_registry_download_with_http(
        user_dirs,
        PendingRegistryDownload {
            source,
            source_key,
            version: listed_version,
            name,
            registry,
            validated_sequence,
            download,
            intent: RegistryDownloadIntent::Version,
        },
        &mut persistent_lock,
        http,
    )
}

fn resolve_registry_revision_with_http<H: RegistryHttp>(
    user_dirs: &UserDirs,
    source: &RegistrySource,
    revision: &str,
    name: &str,
    lock_file: &mut GuardedLockFile<'_>,
    mode: LockMode,
    http: &H,
) -> Result<VerifiedArtifact, String> {
    let install_lock = lock_file.install_lock();
    let project_dir = install_lock.project_dir();
    let source_key = source.source_key();
    let existing_host = lock_file.registry_host_lock(source.hostname()).cloned();
    let registry = resolve_registry(source, existing_host.as_ref(), project_dir, http)?;
    let mut persistent_lock = PersistentLockFile::new(lock_file);
    let RecordedRegistryListing {
        versions,
        validated_sequence,
    } = fetch_registry_versions(&registry, source, &source_key, &mut persistent_lock, http)?;
    let locked_version = if mode == LockMode::Upgrade {
        None
    } else {
        persistent_lock
            .lock_file()
            .find_by_source_key(&source_key)
            .and_then(|entry| match &entry.kind {
                LockEntryKind::RegistryRevision {
                    source: _,
                    revision: locked_revision,
                    version,
                } if locked_revision == revision => Some(version.clone()),
                LockEntryKind::Version {
                    source: _,
                    version: _,
                    constraint: _,
                }
                | LockEntryKind::GithubRelease {
                    source: _,
                    version: _,
                    tag: _,
                    asset_id: _,
                    constraint: _,
                }
                | LockEntryKind::Revision {
                    source: _,
                    revision: _,
                    resolved_sha: _,
                    artifact_id: _,
                }
                | LockEntryKind::RegistryRevision {
                    source: _,
                    revision: _,
                    version: _,
                }
                | LockEntryKind::File { .. } => None,
            })
    };
    let (listed_version, download, selection) = if let Some(locked_version) = locked_version {
        let listed_version =
            require_listed_registry_version(&versions, &locked_version, source_key.as_str(), true)?;
        let download = fetch_registry_download(&registry, source, &locked_version, http)?;
        (listed_version, download, RegistryRevisionSelection::Locked)
    } else {
        let response = fetch_registry_revision_download(&registry, source, revision, http)?;
        let listed_version = require_listed_registry_version(
            &versions,
            &response.version,
            source_key.as_str(),
            false,
        )?;
        (
            listed_version,
            response.download,
            RegistryRevisionSelection::Resolved,
        )
    };
    accept_registry_download_with_http(
        user_dirs,
        PendingRegistryDownload {
            source,
            source_key: &source_key,
            version: listed_version,
            name,
            registry,
            validated_sequence,
            download,
            intent: RegistryDownloadIntent::Revision {
                requested: revision,
                listing: &versions,
                selection,
            },
        },
        &mut persistent_lock,
        http,
    )
}

fn require_listed_registry_version(
    versions: &RegistryVersions,
    version: &str,
    source_key: &str,
    permit_locked_yanked: bool,
) -> Result<ListedVersion, String> {
    let entry = versions
        .versions
        .iter()
        .find(|entry| entry.version == version)
        .ok_or_else(|| {
            format!("Registry provider {source_key} does not contain version {version}")
        })?;
    if entry.yanked && !permit_locked_yanked {
        return Err(format!(
            "Registry provider {source_key} version {version} is yanked and cannot be newly pinned"
        ));
    }
    if entry.yanked {
        eprintln!(
            "carina: warning: registry provider {source_key}@{version} is yanked; continuing because carina-providers.lock pins this version"
        );
    }
    ListedVersion::parse(&entry.version)
}

enum RegistryDownloadIntent<'a> {
    Version,
    Revision {
        requested: &'a str,
        listing: &'a RegistryVersions,
        selection: RegistryRevisionSelection,
    },
}

impl RegistryDownloadIntent<'_> {
    fn published_version_intent(&self) -> PublishedVersionIntent {
        match self {
            Self::Version => PublishedVersionIntent::Version,
            Self::Revision { .. } => PublishedVersionIntent::Revision,
        }
    }
}

struct PendingRegistryDownload<'a> {
    source: &'a RegistrySource,
    source_key: &'a RemoteSourceKey,
    version: ListedVersion,
    name: &'a str,
    registry: ResolvedRegistry,
    validated_sequence: ValidatedRegistrySequence,
    download: RegistryDownload,
    intent: RegistryDownloadIntent<'a>,
}

fn accept_registry_download_with_http<H: RegistryHttp>(
    user_dirs: &UserDirs,
    pending: PendingRegistryDownload<'_>,
    persistent_lock: &mut PersistentLockFile<'_, '_>,
    http: &H,
) -> Result<VerifiedArtifact, String> {
    let PendingRegistryDownload {
        source,
        source_key,
        version,
        name,
        registry,
        validated_sequence,
        download,
        intent,
    } = pending;
    let install_lock = persistent_lock.install_lock();
    let project_dir = install_lock.project_dir();
    let version_string = version.raw.as_str();
    let download_url =
        parse_registry_resource_url(&download.download_url, "registry download URL")?;
    let transparency_log_present = download.transparency_log.is_some();
    let VerifiedRegistryLockPin {
        existing_constraint,
        expected_signer,
    } = verify_registry_lock_pin(
        persistent_lock,
        ResolvedPublishedArtifact {
            source_key,
            version: version_string,
            shasum: &download.shasum,
            intent: intent.published_version_intent(),
        },
        &registry,
        download.signature.as_ref(),
        transparency_log_present,
    )?;
    // Transparency-log presence is an independently accepted promotion, so
    // the pin check records it before this downstream signature-type gate.
    if let Some(signature) = &download.signature {
        signing::ensure_supported_signature_type(&signature.r#type)?;
    }
    let provider_context = format!("registry provider '{name}' ({source_key}@{version_string})");
    let signed = download.signature.as_ref().zip(expected_signer);

    let artifact = obtain_registry_artifact(
        RegistryArtifactRequest {
            user_dirs,
            install_lock,
            source: source_key,
            version: version_string,
            download_url: &download_url,
            expected_shasum: &download.shasum,
            context: &provider_context,
            intent: intent.published_version_intent(),
        },
        http,
    )
    .map_err(|error| error.to_string())?;

    let verified_signature = match signed {
        Some((signature, expected_signer)) => {
            let bundle = fetch_signature_bundle(signature, http)
                .map_err(|error| format!("{provider_context}: {error}"))?;
            match verify_and_decide_signer(
                artifact.digest(),
                &bundle,
                &expected_signer,
                &version,
                source_key.as_str(),
                project_dir,
                http,
            ) {
                Ok(verified) => Some(verified),
                Err(error) => {
                    artifact.remove_if_cached();
                    return Err(format!("{provider_context}: {error}"));
                }
            }
        }
        None => None,
    };
    let origin_downloaded = artifact.is_origin_download();

    let kind = match intent {
        RegistryDownloadIntent::Version => LockEntryKind::Version {
            source: source.clone(),
            version: version.raw.clone(),
            constraint: existing_constraint,
        },
        RegistryDownloadIntent::Revision {
            requested,
            listing,
            selection,
        } => {
            if let Err(error) = bind_registry_revision_with_selection(
                requested,
                &version,
                listing,
                verified_signature.as_ref().map(|(identity, _)| identity),
                selection,
            ) {
                artifact.remove_if_cached();
                return Err(error);
            }
            LockEntryKind::RegistryRevision {
                source: source.clone(),
                revision: requested.to_string(),
                version: version.raw.clone(),
            }
        }
    };

    let entry = LockEntry {
        name: name.to_string(),
        kind: kind.clone(),
        sha256: download.shasum.clone(),
        registry: None,
    };
    let artifact = artifact
        .publish(&entry, name)
        .map_err(|error| error.to_string())?;

    if let Some((_, acceptance)) = &verified_signature {
        let transition = acceptance.transition.clone();
        persistent_lock.record_signer_acceptance(source_key, acceptance.clone())?;
        if transition != SignerTransition::Unchanged {
            eprintln!("carina: updated verified signer pins for {source_key}: {transition:?}");
        }
    }

    let artifact_sha256 = download.shasum.clone();
    persistent_lock.upsert_registry_provider(RegistryProviderLockEntry {
        name: name.to_string(),
        source: source_key.clone(),
        kind,
        sha256: download.shasum,
        registry,
        validated_sequence,
    })?;
    // Registry discovery legitimately permits artifacts on a different host.
    // `obtain_registry_artifact` already matched the shasum; require the
    // unforgeable signer identity from verification before minting user trust.
    if origin_downloaded && let Some((verified_signer, acceptance)) = &verified_signature {
        let signer = RegistrySignatureProtection::Required(acceptance.next.clone());
        record_verified_registry_origin_download(
            user_dirs,
            source_key,
            download_url.as_str(),
            &artifact_sha256,
            &signer,
            verified_signer,
        )?;
    }
    Ok(artifact)
}

fn annotate_version_lock_entry(
    source: &RemoteSourceKey,
    version: &str,
    constraint: Option<&VersionConstraint>,
    lock_file: &mut LockFile,
) {
    if let Some(entry) = lock_file.provider.iter_mut().find(|entry| {
        LockFile::sources_match(&entry.source(), source.as_str())
            && matches!(
                &entry.kind,
                LockEntryKind::Version { source: _,
                    version: locked_version,
                    constraint: _
                } if locked_version == version
            )
    }) && let LockEntryKind::Version {
        constraint: locked_constraint,
        ..
    } = &mut entry.kind
    {
        *locked_constraint = constraint.map(|constraint| constraint.raw.clone());
    }
}

fn annotate_github_release_lock_entry(
    source: &RemoteSourceKey,
    version: &Version,
    constraint: Option<&VersionConstraint>,
    lock_file: &mut LockFile,
) {
    if let Some(entry) = lock_file.provider.iter_mut().find(|entry| {
        LockFile::sources_match(&entry.source(), source.as_str())
            && matches!(
                &entry.kind,
                LockEntryKind::GithubRelease { source: _,
                    version: locked_version,
                    tag: _,
                    asset_id: _,
                    constraint: _
                } if locked_version == version
            )
    }) && let LockEntryKind::GithubRelease {
        source: _,
        version: _,
        tag: _,
        asset_id: _,
        constraint: locked_constraint,
    } = &mut entry.kind
    {
        *locked_constraint = constraint.map(|constraint| constraint.raw.clone());
    }
}

/// A GitHub release selected from fresh API metadata, or release coordinates
/// restored from a typed lock entry that still require origin verification.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedGithubRelease {
    Verified(VerifiedReleaseAsset),
    Locked {
        version: Version,
        tag: ReleaseTag,
        asset_id: AssetId,
    },
}

impl ResolvedGithubRelease {
    fn from_selected_release(
        repo: RepoSlug,
        release: GithubRelease,
    ) -> Result<Self, ReleaseAssetVerificationError> {
        verify_fresh_release_asset(repo, release).map(Self::Verified)
    }

    fn from_lock_entry(version: Version, tag: ReleaseTag, asset_id: AssetId) -> Self {
        Self::Locked {
            version,
            tag,
            asset_id,
        }
    }

    fn version(&self) -> &Version {
        match self {
            Self::Verified(asset) => asset.version(),
            Self::Locked {
                version,
                tag: _,
                asset_id: _,
            } => version,
        }
    }

    fn tag(&self) -> &ReleaseTag {
        match self {
            Self::Verified(asset) => asset.tag(),
            Self::Locked {
                version: _,
                tag,
                asset_id: _,
            } => tag,
        }
    }

    fn asset_id(&self) -> AssetId {
        match self {
            Self::Verified(asset) => asset.asset_id(),
            Self::Locked {
                version: _,
                tag: _,
                asset_id,
            } => *asset_id,
        }
    }

    fn verified_asset_for_download<G: GithubHttp + ?Sized>(
        &self,
        repo: &RepoSlug,
        github: &GithubApi<'_, G>,
    ) -> Result<VerifiedReleaseAsset, String> {
        match self {
            Self::Verified(asset) => Ok(asset.clone()),
            Self::Locked {
                version,
                tag,
                asset_id,
            } => github
                .verify_locked_release_asset(repo, version, tag, *asset_id)
                .map_err(|error| format!("Failed to verify locked GitHub release asset: {error}")),
        }
    }
}

fn resolve_github_provider_with_clients<G>(
    user_dirs: &UserDirs,
    source: &GithubSource,
    resolved: &ResolvedGithubRelease,
    constraint: Option<&VersionConstraint>,
    name: &str,
    lock_file: &mut GuardedLockFile<'_>,
    github: &GithubApi<'_, G>,
) -> Result<VerifiedArtifact, String>
where
    G: GithubHttp + ?Sized,
{
    let asset_id = resolved.asset_id();
    let repo = RepoSlug::try_from(source).map_err(|error| error.to_string())?;
    let install_lock = lock_file.install_lock();
    let project_dir = install_lock.project_dir();
    let source_key = source.source_key();
    let version = resolved.version();
    let artifact_pin = lookup_github_release_artifact_pin(lock_file, &source_key, version, name);

    // Machine-local caches are accelerators, not trust anchors. Without both a
    // matching lock pin and cache permission, project and global cache entries
    // are skipped and the artifact is downloaded from its origin. Every remote
    // source needs a user-owned origin record for that permission.
    // This deliberately preserves issue #2032 only for user-verified cache hits.
    let wasm_path = cache_path_github_release(project_dir, &source_key, version);
    if install_lock
        .project_artifact(&wasm_path)
        .map_err(|error| error.to_string())?
        .exists()
        && let Some((lock_entry, pin)) = artifact_pin.lock_pin()
        && let Some(permit) = artifact_pin.cache_reuse_permit(user_dirs)
    {
        let pin = pin.clone();
        let verified = match VerifiedArtifact::from_cache(&permit, lock_entry, name, install_lock) {
            Ok(verified) => verified,
            Err(VerifiedArtifactError::ChecksumMismatch(mismatch)) => {
                let removal = install_lock.remove_project_artifact(&wasm_path);
                return Err((*mismatch).after_cache_removal(wasm_path.display(), removal));
            }
            Err(VerifiedArtifactError::Other(message)) => return Err(message),
        };
        record_verified_github_release_pin(lock_file, &verified, source, pin, resolved, name);
        return Ok(verified);
    }

    // A global cache hit requires the same lock pin and cache permission.
    if let Some((lock_entry, pin)) = artifact_pin.lock_pin()
        && let Some(permit) = artifact_pin.cache_reuse_permit(user_dirs)
        && let Some(global_wasm) = global_cache_path_github_release(user_dirs, &source_key, version)
        && global_wasm.as_path().exists()
    {
        let pin = pin.clone();
        let verified = match install_project_artifact_from_global_cache(
            &permit,
            install_lock,
            &ResolvedPath::new(global_wasm.as_path()).map_err(|error| error.to_string())?,
            &wasm_path,
            lock_entry,
            name,
        ) {
            Ok(verified) => verified,
            Err(VerifiedArtifactError::ChecksumMismatch(mismatch)) => {
                let removal = fs::remove_file(global_wasm.as_path());
                return Err((*mismatch).after_cache_removal(global_wasm.display(), removal));
            }
            Err(VerifiedArtifactError::Other(message)) => return Err(message),
        };
        record_verified_github_release_pin(lock_file, &verified, source, pin, resolved, name);
        eprintln!(
            "Installed WASM provider '{}' from global cache ({}@{})",
            name, source_key, version
        );
        return Ok(verified);
    }

    let verified_asset = resolved.verified_asset_for_download(&repo, github)?;
    let mut staged = StagedArtifact::for_project(install_lock, &wasm_path).map_err(|error| {
        format!(
            "Failed to stage provider artifact {}: {error}",
            wasm_path.display()
        )
    })?;
    eprintln!(
        "Downloading WASM provider '{}' from GitHub {}/{} tag '{}' asset id {}",
        name,
        repo.owner(),
        repo.repo(),
        resolved.tag(),
        asset_id
    );
    let (bytes, download_location) = github
        .download_release_asset(verified_asset)
        .map_err(|error| {
            format!(
                "Failed to download GitHub release asset id {asset_id} for tag '{}': {error}",
                resolved.tag()
            )
        })?
        .into_parts();
    staged
        .write_all(&bytes)
        .map_err(|error| format!("Failed to write downloaded file: {error}"))?;

    let artifact = match publish_download(user_dirs, staged, artifact_pin, download_location)? {
        DownloadedArtifact::Verified { artifact, pin } => {
            record_verified_github_release_pin(lock_file, &artifact, source, pin, resolved, name);
            *artifact
        }
        DownloadedArtifact::FirstUse(artifact) => {
            let entry = LockEntry {
                name: name.to_string(),
                kind: LockEntryKind::GithubRelease {
                    source: source.clone(),
                    version: version.clone(),
                    tag: resolved.tag().clone(),
                    asset_id,
                    constraint: constraint.map(|constraint| constraint.raw.clone()),
                },
                sha256: artifact.sha256().to_string(),
                registry: None,
            };
            let verified = artifact
                .verify(&entry, name)
                .map_err(|error| error.to_string())?;
            lock_file.upsert(entry);
            verified
        }
    };
    // Save to global cache
    if let Some(global_wasm) = global_cache_path_github_release(user_dirs, &source_key, version) {
        let _ = install_global_artifact_atomically(
            &install_lock
                .project_artifact(artifact.path())
                .map_err(|error| error.to_string())?,
            &global_wasm,
        );
    }
    eprintln!(
        "Installed WASM provider '{}' ({}@{})",
        name, source_key, version
    );
    Ok(artifact)
}

#[derive(Debug)]
enum ResolvedProviderArtifact {
    File {
        path: WasmArtifactPath,
        source: FileSource,
    },
    Remote(Box<VerifiedArtifact>),
}

impl ResolvedProviderArtifact {
    fn path(&self) -> &WasmArtifactPath {
        match self {
            Self::File { path, .. } => path,
            Self::Remote(artifact) => artifact.path(),
        }
    }

    fn into_path(self) -> WasmArtifactPath {
        match self {
            Self::File { path, .. } => path,
            Self::Remote(artifact) => artifact.path().clone(),
        }
    }
}

/// Resolve a single provider config with lock file management.
///
/// Handles version validation, lock file load/save, and delegation to `resolve_provider`.
///
/// ```compile_fail
/// use carina_core::{UserDirs, parser::ProviderConfig};
/// use carina_provider_resolver::{ProviderInstallLock, resolve_single_config};
/// fn load(dirs: &UserDirs, lock: &ProviderInstallLock, full: &ProviderConfig) {
///     let _ = resolve_single_config(dirs, lock, full);
/// }
/// ```
pub fn resolve_single_config(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    config: &ProviderLoadingConfig,
) -> Result<WasmArtifactPath, String> {
    resolve_single_config_with_http(
        user_dirs,
        install_lock,
        config,
        &UreqRegistryHttp::default(),
    )
}

fn resolve_single_config_with_http<H: RegistryHttp>(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    config: &ProviderLoadingConfig,
    http: &H,
) -> Result<WasmArtifactPath, String> {
    let source = config
        .source()
        .ok_or_else(|| format!("Provider '{}' has no source", config.name()))?;

    let mut lock_file = install_lock
        .load_lock_file_or_default()
        .map_err(|error| error.to_string())?;

    let artifact_path = resolve_config_with_http(
        user_dirs,
        config,
        source,
        &mut lock_file,
        LockMode::Normal,
        http,
    )?;

    lock_file
        .save()
        .map_err(|e| format!("Failed to save carina-providers.lock: {e}"))?;

    Ok(artifact_path.into_path())
}

fn resolve_config_with_http<H: RegistryHttp>(
    user_dirs: &UserDirs,
    config: &ProviderLoadingConfig,
    source: &ProviderSource,
    lock_file: &mut GuardedLockFile<'_>,
    mode: LockMode,
    http: &H,
) -> Result<ResolvedProviderArtifact, String> {
    let github_http = UreqGithubHttp::default();
    let token_provider = EnvironmentGithubTokenProvider;
    let github = GithubApi::with_token_provider(&github_http, &token_provider);
    resolve_config_with_clients(user_dirs, config, source, lock_file, mode, http, &github)
}

fn resolve_config_with_clients<R, G>(
    user_dirs: &UserDirs,
    config: &ProviderLoadingConfig,
    source: &ProviderSource,
    lock_file: &mut GuardedLockFile<'_>,
    mode: LockMode,
    registry_http: &R,
    github: &GithubApi<'_, G>,
) -> Result<ResolvedProviderArtifact, String>
where
    R: RegistryHttp,
    G: GithubHttp + ?Sized,
{
    resolve_config_unnamed(
        user_dirs,
        config,
        source,
        lock_file,
        mode,
        registry_http,
        github,
    )
    .map_err(|error| {
        let quoted_name = format!("'{}'", config.name());
        if error.contains(&quoted_name) {
            error
        } else {
            format!("provider {quoted_name}: {error}")
        }
    })
}

fn resolve_config_unnamed<R, G>(
    user_dirs: &UserDirs,
    config: &ProviderLoadingConfig,
    source: &ProviderSource,
    lock_file: &mut GuardedLockFile<'_>,
    mode: LockMode,
    registry_http: &R,
    github: &GithubApi<'_, G>,
) -> Result<ResolvedProviderArtifact, String>
where
    R: RegistryHttp,
    G: GithubHttp + ?Sized,
{
    let install_lock = lock_file.install_lock();
    let remote_source = match source {
        ProviderSource::File(file_source) => {
            return resolve_file_provider(install_lock, config.name(), file_source, lock_file).map(
                |path| ResolvedProviderArtifact::File {
                    path,
                    source: file_source.clone(),
                },
            );
        }
        ProviderSource::Remote(remote_source) => remote_source,
    };
    let artifact = match (remote_source, config.revision()) {
        (RemoteSource::Registry(registry_source), Some(revision)) => {
            resolve_registry_revision_with_http(
                user_dirs,
                registry_source,
                revision,
                config.name(),
                lock_file,
                mode,
                registry_http,
            )?
        }
        (RemoteSource::GithubDirect(github_source), Some(revision)) => {
            let (artifact, _sha) = crate::revision_resolver::resolve_provider_by_revision_with_api(
                user_dirs,
                lock_file,
                github_source,
                revision,
                config.name(),
                mode,
                github,
            )?;
            artifact
        }
        (RemoteSource::Registry(registry_source), None) => {
            let source_key = registry_source.source_key();
            let version = if mode != LockMode::Upgrade {
                try_reuse_locked_registry_version(&source_key, config.version(), lock_file)
            } else {
                None
            }
            .map(Ok)
            .unwrap_or_else(|| {
                resolve_registry_version_with_http(
                    registry_source,
                    &source_key,
                    config.name(),
                    config.version(),
                    lock_file,
                    registry_http,
                )
            })?;
            let artifact = resolve_registry_provider_with_http(
                user_dirs,
                registry_source,
                &source_key,
                &version,
                config.name(),
                lock_file,
                registry_http,
            )?;
            annotate_version_lock_entry(&source_key, &version, config.version(), lock_file);
            artifact
        }
        (RemoteSource::GithubDirect(github_source), None) => {
            let source_key = github_source.source_key();
            let release = resolve_github_release(
                github_source,
                config.name(),
                config.version(),
                lock_file,
                mode,
                github,
            )?;
            let artifact = resolve_github_provider_with_clients(
                user_dirs,
                github_source,
                &release,
                config.version(),
                config.name(),
                lock_file,
                github,
            )?;
            annotate_github_release_lock_entry(
                &source_key,
                release.version(),
                config.version(),
                lock_file,
            );
            artifact
        }
    };
    let entry = lock_file
        .find_by_remote_config(config, remote_source)
        .ok_or_else(|| {
            format!(
                "resolved provider source {} has no matching lock entry",
                remote_source.source_key()
            )
        })?;
    let artifact = artifact
        .with_lock_entry(entry, config.name())
        .map_err(|error| error.to_string())?;
    Ok(ResolvedProviderArtifact::Remote(Box::new(artifact)))
}

fn resolve_file_provider(
    install_lock: &ProviderInstallLock,
    provider_name: &str,
    source: &FileSource,
    lock_file: &mut LockFile,
) -> Result<WasmArtifactPath, String> {
    let file_path = source.path();
    let src_path = WasmArtifactPath::new(PathBuf::from(file_path), provider_name)?;
    let source_label = carina_core::paths::DisplayPath::new(src_path.as_path())
        .map_err(|error| error.to_string())?;
    let source_path = install_lock
        .project_dir()
        .join_display(&source_label)
        .map_err(|error| error.to_string())?;
    if !source_path.exists() {
        return Err(format!(
            "Provider '{}': file source not found: {}",
            provider_name, file_path
        ));
    }
    let dest = file_provider_cache_path(install_lock.project_dir(), &src_path, provider_name)?;
    let sha = install_project_artifact_atomically(install_lock, &source_path, &dest)
        .map_err(|e| format!("Failed to link file:// provider: {e}"))?;

    lock_file.upsert(LockEntry {
        name: provider_name.to_string(),
        kind: LockEntryKind::File {
            source: source.clone(),
        },
        sha256: sha,
        registry: None,
    });

    Ok(dest)
}

fn file_provider_cache_path(
    base_dir: &ResolvedPath,
    src_path: &WasmArtifactPath,
    _provider_name: &str,
) -> Result<WasmArtifactPath, String> {
    let file_name = src_path
        .as_path()
        .file_stem()
        .unwrap_or_else(|| std::ffi::OsStr::new("provider"));
    let dest = Path::new(".carina")
        .join("providers")
        .join("file")
        .join(file_name)
        .join(
            src_path
                .as_path()
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("provider.wasm")),
        );
    Ok(WasmArtifactPath::in_project_cache(base_dir, &dest))
}

/// Resolve a `file://` provider at its source path without copying it.
///
/// The LSP uses this direct-source view so its drift poll observes the same
/// file it loads, while still retaining typed file provenance.
pub fn find_file_provider_source(
    base_dir: &ResolvedPath,
    config: &ProviderLoadingConfig,
) -> Result<InstalledProvider, String> {
    let source = config
        .source()
        .ok_or_else(|| format!("Provider '{}' has no source", config.name()))?;
    let file_source = match source {
        ProviderSource::File(file_source) => file_source.clone(),
        ProviderSource::Remote(_) => {
            return Err(format!(
                "Provider '{}' is not a file:// source",
                config.name()
            ));
        }
    };
    let file_path = file_source.path();
    let path = PathBuf::from(file_path);
    let source_label =
        carina_core::paths::DisplayPath::new(&path).map_err(|error| error.to_string())?;
    if !base_dir
        .join_display(&source_label)
        .map_err(|error| error.to_string())?
        .exists()
    {
        return Err(format!("file not found: {file_path}"));
    }
    let path = WasmArtifactPath::new(path, config.name())?;
    InstalledProvider::file_source(path, config.name().to_owned(), file_source, base_dir)
}

fn lock_entry_matches_remote_config(
    entry: &LockEntry<RegistryLock>,
    config: &ProviderLoadingConfig,
) -> bool {
    match (config.revision(), &entry.kind) {
        (
            Some(requested),
            LockEntryKind::RegistryRevision { revision, .. }
            | LockEntryKind::Revision { revision, .. },
        ) => revision == requested,
        (None, LockEntryKind::Version { version, .. }) => config
            .version()
            .is_none_or(|constraint| constraint.matches(version).unwrap_or(false)),
        (None, LockEntryKind::GithubRelease { version, .. }) => config
            .version()
            .is_none_or(|constraint| constraint.req.matches(version)),
        (Some(_), LockEntryKind::Version { .. } | LockEntryKind::GithubRelease { .. })
        | (None, LockEntryKind::Revision { .. } | LockEntryKind::RegistryRevision { .. })
        | (_, LockEntryKind::File { .. }) => false,
    }
}

fn select_locked_artifact<'lock>(
    base_dir: &ResolvedPath,
    config: &ProviderLoadingConfig,
    remote_source: &RemoteSource,
    lock_file: &'lock LockFile,
) -> Result<Option<LockArtifactSelection<'lock>>, String> {
    lock_file
        .find_by_remote_config(config, remote_source)
        .map(|lock_entry| lock_artifact_selection(base_dir, lock_entry, config.name()))
        .transpose()
}

fn installed_provider_from_lock(
    provider_name: &str,
    selection: LockArtifactSelection<'_>,
    project_dir: &ResolvedPath,
) -> Result<InstalledProvider, String> {
    // Registry pins are recorded only after registry shasum and signature
    // verification. Matching the installed bytes to that lock SHA is the
    // offline proof, so runtime loading never needs a signature-bundle fetch.
    let verified = VerifiedArtifact::from_selection(selection, provider_name, project_dir)
        .map_err(|error| error.to_string())?;
    Ok(InstalledProvider::from_verified(
        verified,
        provider_name.to_string(),
    ))
}

/// Cheap filesystem metadata used to detect in-place provider changes without
/// hashing provider bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMetadataFingerprint {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
}

/// Metadata for the selected provider artifact and its project lock file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderArtifactFingerprint {
    pub artifact: Option<FileMetadataFingerprint>,
    pub lock_file: Option<FileMetadataFingerprint>,
}

fn file_metadata_fingerprint(path: &ResolvedPath) -> Option<FileMetadataFingerprint> {
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some(FileMetadataFingerprint {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        dev: metadata.dev(),
        #[cfg(unix)]
        ino: metadata.ino(),
    })
}

/// Observe the artifact selected for `config` and `carina-providers.lock`.
///
/// This intentionally does not hash bytes or construct an [`InstalledProvider`].
/// It is suitable for frequent drift polling; actual loads still go through
/// [`find_installed_provider`] and lock-pin verification.
pub fn provider_artifact_fingerprint(
    base_dir: &ResolvedPath,
    config: &ProviderLoadingConfig,
) -> ProviderArtifactFingerprint {
    let lock_file = base_dir
        .join(PROVIDER_LOCK_FILE_NAME)
        .ok()
        .and_then(|path| file_metadata_fingerprint(&path));
    let artifact = match config.source() {
        Some(ProviderSource::File(file_source)) => {
            WasmArtifactPath::new(PathBuf::from(file_source.path()), config.name())
                .ok()
                .and_then(|path| {
                    carina_core::paths::DisplayPath::new(path.as_path())
                        .and_then(|label| base_dir.join_display(&label))
                        .ok()
                        .and_then(|path| file_metadata_fingerprint(&path))
                })
        }
        Some(ProviderSource::Remote(remote_source)) => {
            let Some(loaded_lock) = LockFile::load(base_dir).ok().flatten() else {
                return ProviderArtifactFingerprint {
                    artifact: None,
                    lock_file,
                };
            };
            match select_locked_artifact(base_dir, config, remote_source, &loaded_lock) {
                Ok(Some(selection)) => file_metadata_fingerprint(&selection.path),
                Ok(None) | Err(_) => None,
            }
        }
        None => None,
    };
    ProviderArtifactFingerprint {
        artifact,
        lock_file,
    }
}

/// Find an already-installed provider without downloading.
///
/// Checks the project-local provider cache and lock file. For `file://`
/// providers, the returned artifact always retains the lock/file
/// provenance that selected it. This is used by the LSP to avoid
/// editor-triggered downloads as well as by CLI load paths after `carina init`
/// has installed the artifact.
pub fn find_installed_provider(
    base_dir: &ResolvedPath,
    config: &ProviderLoadingConfig,
) -> Result<InstalledProvider, String> {
    let io_base = base_dir.clone();
    let base_dir = &io_base;
    let source = config
        .source()
        .ok_or_else(|| format!("Provider '{}' has no source", config.name()))?;

    let remote_source = match source {
        ProviderSource::File(file_source) => {
            let src = WasmArtifactPath::new(PathBuf::from(file_source.path()), config.name())?;
            let dest = file_provider_cache_path(base_dir, &src, config.name())?;
            if dest
                .resolve(&io_base)
                .map_err(|error| error.to_string())?
                .exists()
            {
                return InstalledProvider::file_source(
                    dest,
                    config.name().to_owned(),
                    file_source.clone(),
                    &io_base,
                );
            }
            return Err(format!(
                "not installed. Run `{}`",
                ProjectCommand::for_display_path("init", base_dir.display())
            ));
        }
        ProviderSource::Remote(remote_source) => remote_source,
    };
    let lock_file = LockFile::load(&io_base)
        .map_err(|error| error.to_string())?
        .unwrap_or_default();

    // Only the project-local `.carina/` counts. The global plugin cache is an
    // install-time optimization consulted by `carina init`; treating it as a
    // runtime source lets validate/plan/apply silently succeed when a prior
    // project already pulled this provider and the current project has no
    // local install yet (issue #2018).
    if let Some(selection) = select_locked_artifact(base_dir, config, remote_source, &lock_file)? {
        if selection.path.exists() {
            return installed_provider_from_lock(config.name(), selection, &io_base);
        }
        return Err(missing_locked_artifact_error(
            &base_dir.source_label(),
            &selection.pin,
            config.revision(),
        ));
    }

    if let Some(revision) = config.revision() {
        return Err(format!(
            "not installed. Run `{}` to install (revision: {revision})",
            ProjectCommand::for_display_path("init", base_dir.display())
        ));
    }

    Err(format!(
        "not installed. Run `{}`",
        ProjectCommand::for_display_path("init", base_dir.display())
    ))
}

fn try_reuse_locked_registry_version(
    source: &RemoteSourceKey,
    constraint: Option<&VersionConstraint>,
    lock_file: &LockFile,
) -> Option<String> {
    lock_file.provider.iter().find_map(|entry| {
        if !LockFile::sources_match(&entry.source(), source.as_str()) {
            return None;
        }
        match &entry.kind {
            LockEntryKind::Version {
                source: _,
                version,
                constraint: _,
            } if constraint
                .is_none_or(|constraint| constraint.matches(version).unwrap_or(false)) =>
            {
                Some(version.clone())
            }
            LockEntryKind::Version {
                source: _,
                version: _,
                constraint: _,
            }
            | LockEntryKind::GithubRelease {
                source: _,
                version: _,
                tag: _,
                asset_id: _,
                constraint: _,
            }
            | LockEntryKind::Revision {
                source: _,
                revision: _,
                resolved_sha: _,
                artifact_id: _,
            }
            | LockEntryKind::RegistryRevision {
                source: _,
                revision: _,
                version: _,
            }
            | LockEntryKind::File { .. } => None,
        }
    })
}

fn try_reuse_locked_github_release(
    source: &RemoteSourceKey,
    constraint: Option<&VersionConstraint>,
    lock_file: &LockFile,
) -> Result<Option<ResolvedGithubRelease>, String> {
    Ok(lock_file.provider.iter().find_map(|entry| {
        if !LockFile::sources_match(&entry.source(), source.as_str()) {
            return None;
        }
        match &entry.kind {
            LockEntryKind::GithubRelease {
                source: _,
                version,
                tag,
                asset_id,
                constraint: _,
            } if constraint.is_none_or(|constraint| constraint.req.matches(version)) => Some(
                ResolvedGithubRelease::from_lock_entry(version.clone(), tag.clone(), *asset_id),
            ),
            LockEntryKind::GithubRelease {
                source: _,
                version: _,
                tag: _,
                asset_id: _,
                constraint: _,
            }
            | LockEntryKind::Version {
                source: _,
                version: _,
                constraint: _,
            }
            | LockEntryKind::Revision {
                source: _,
                revision: _,
                resolved_sha: _,
                artifact_id: _,
            }
            | LockEntryKind::RegistryRevision {
                source: _,
                revision: _,
                version: _,
            }
            | LockEntryKind::File { .. } => None,
        }
    }))
}

fn resolve_github_release<G: GithubHttp + ?Sized>(
    source: &GithubSource,
    provider_name: &str,
    constraint: Option<&VersionConstraint>,
    lock_file: &mut GuardedLockFile<'_>,
    mode: LockMode,
    github: &GithubApi<'_, G>,
) -> Result<ResolvedGithubRelease, String> {
    let source_key = source.source_key();
    let repo = RepoSlug::try_from(source).map_err(|error| error.to_string())?;
    if mode != LockMode::Upgrade
        && let Some(release) = try_reuse_locked_github_release(&source_key, constraint, lock_file)?
    {
        return Ok(release);
    }

    match constraint {
        Some(constraint) => {
            let releases = fetch_releases_with_api(source, github)?;
            let release = resolve_from_releases(&releases, &constraint.req)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| {
                    let available = releases
                        .iter()
                        .map(|release| release.tag().as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "No release of '{}' matches constraint '{}'. Available: {}",
                        provider_name, constraint.raw, available
                    )
                })?;
            ResolvedGithubRelease::from_selected_release(repo, release)
                .map_err(|error| error.to_string())
        }
        None => ResolvedGithubRelease::from_selected_release(
            repo,
            fetch_latest_release_with_api(source, github)?,
        )
        .map_err(|error| error.to_string()),
    }
}

fn resolve_registry_version_with_http<H: RegistryHttp>(
    source: &RegistrySource,
    source_key: &RemoteSourceKey,
    provider_name: &str,
    constraint: Option<&VersionConstraint>,
    lock_file: &mut GuardedLockFile<'_>,
    http: &H,
) -> Result<String, String> {
    let install_lock = lock_file.install_lock();
    let project_dir = install_lock.project_dir();
    let existing_host = lock_file.registry_host_lock(source.hostname()).cloned();
    let registry = resolve_registry(source, existing_host.as_ref(), project_dir, http)?;
    let RecordedRegistryListing { versions, .. } = {
        let mut persistent_lock = PersistentLockFile::new(lock_file);
        fetch_registry_versions(&registry, source, source_key, &mut persistent_lock, http)?
    };
    let candidates = SelectableRegistryVersions::from_listing(&versions.versions);
    select_registry_version(&candidates, provider_name, constraint)
}

/// How strictly `resolve_all` treats a pre-existing lock file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    /// Default for `carina init`: error on mismatch between `.crn` and lock,
    /// but a provider absent from the lock (first-time add) is accepted.
    Normal,
    /// Re-resolve every configured provider while retaining unrelated lock
    /// entries. Set by `carina init --upgrade`.
    Upgrade,
    /// Strict CI mode: the lock must match the `.crn` exactly. A provider
    /// present in `.crn` but missing from the lock is an error.
    /// Set by `carina init --locked`. Mirrors Cargo's `--locked`.
    Locked,
}

#[derive(Debug)]
pub enum ResolveAllError {
    LockMismatch(String),
    Egress(Box<EgressInitializationError>),
    Credentials(Box<CredentialInitializationError>),
    Other(String),
}

impl fmt::Display for ResolveAllError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LockMismatch(error) => error.fmt(formatter),
            Self::Egress(error) => error.fmt(formatter),
            Self::Credentials(error) => error.fmt(formatter),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ResolveAllError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::LockMismatch(_) => None,
            Self::Egress(error) => error.source(),
            Self::Credentials(error) => error.source(),
            Self::Other(_) => None,
        }
    }
}

impl From<CredentialInitializationError> for ResolveAllError {
    fn from(error: CredentialInitializationError) -> Self {
        Self::Credentials(Box::new(error))
    }
}

#[derive(Debug)]
pub enum CredentialInitializationError {
    Artifact(Box<ProviderArtifactLoadError<crate::CredentialSectionError>>),
    LockedConsent(crate::CredentialConsentError),
    Consent(crate::CredentialConsentError),
    NonInteractive(crate::CanonicalSource),
    Refused(crate::CanonicalSource),
    Prompt(io::Error),
}
impl fmt::Display for CredentialInitializationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Artifact(error) => error.fmt(f),
            Self::LockedConsent(error) => {
                write!(f, "locked credential consent is missing or stale: {error}")
            }
            Self::Consent(error) => error.fmt(f),
            Self::NonInteractive(source) => write!(
                f,
                "provider source {source} requires explicit consent to read environment variables, but stdin is not a terminal; re-run with `--accept-credentials {source}` or add the source to the comma-separated CARINA_ACCEPT_CREDENTIALS list"
            ),
            Self::Refused(source) => write!(
                f,
                "provider source {source} was not allowed to read environment variables"
            ),
            Self::Prompt(error) => write!(f, "failed to read credential consent: {error}"),
        }
    }
}
impl std::error::Error for CredentialInitializationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Artifact(error) => error.source(),
            Self::LockedConsent(error) | Self::Consent(error) => error.source(),
            Self::Prompt(error) => Some(error),
            Self::NonInteractive(_) | Self::Refused(_) => None,
        }
    }
}

impl From<EgressInitializationError> for ResolveAllError {
    fn from(error: EgressInitializationError) -> Self {
        Self::Egress(Box::new(error))
    }
}

impl From<String> for ResolveAllError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

#[derive(Debug)]
pub enum EgressInitializationError {
    Artifact(Box<ProviderArtifactLoadError<crate::EgressSectionError>>),
    LockedConsent(crate::EgressConsentError),
    Consent(crate::EgressConsentError),
    NonInteractive { source: crate::CanonicalSource },
    Refused { source: crate::CanonicalSource },
    Prompt(io::Error),
}

impl fmt::Display for EgressInitializationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Artifact(source) => source.fmt(formatter),
            Self::LockedConsent(source) => write!(
                formatter,
                "locked egress consent is missing or stale: {source}"
            ),
            Self::Consent(source) => source.fmt(formatter),
            Self::NonInteractive { source } => write!(
                formatter,
                "provider source {source} requires explicit egress consent, but stdin is not a terminal; re-run with `--accept-egress {source}` or add the source to the comma-separated CARINA_ACCEPT_EGRESS list"
            ),
            Self::Refused { source } => {
                write!(
                    formatter,
                    "egress consent was not granted for provider source {source}"
                )
            }
            Self::Prompt(source) => write!(formatter, "failed to read egress consent: {source}"),
        }
    }
}

impl std::error::Error for EgressInitializationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Artifact(source) => source.source(),
            Self::Consent(source) => source.source(),
            Self::LockedConsent(_)
            | Self::Prompt(_)
            | Self::NonInteractive { .. }
            | Self::Refused { .. } => None,
        }
    }
}

/// Compare `.crn` provider configs against the lock file and return an
/// error when they disagree. Silent rewrites of the lock on mismatch were
/// defeating the reproducibility contract (issue #2026); every mature tool
/// (Cargo, npm ci, Terraform, Bundler) errors instead.
///
/// Categories detected:
/// - Version constraint that no longer accepts the locked version.
/// - `.crn` switched from version mode to revision mode (or vice versa)
///   since the lock was written.
/// - Same mode but different revision.
/// - (`--locked` only) provider present in `.crn` but missing from the lock.
///
/// Orphan lock entries (present in lock, absent in `.crn`) are intentionally
/// not reported here and remain retained by every resolution mode.
/// `project_dir` is the user-facing project argument rendered in any mismatch
/// remediation.
pub fn check_lock_mismatch(
    providers: &[ProviderLoadingConfig],
    lock_file: &LockFile,
    mode: LockMode,
    project_dir: &ResolvedPath,
) -> Result<(), String> {
    if mode == LockMode::Upgrade {
        return Ok(());
    }
    let mismatch_error =
        |name, lock_shape, crn_shape| mismatch_error(name, lock_shape, crn_shape, project_dir);

    for config in providers {
        let remote_source = match config.source() {
            Some(ProviderSource::Remote(source)) => source,
            // No source or file source — either the resolver skips it or the
            // sha256 is refreshed every run, so there's nothing to mismatch.
            Some(ProviderSource::File(_)) | None => continue,
        };
        let source_key = remote_source.source_key();

        let lock_entry = match lock_file.find_by_source_key(&source_key) {
            Some(first_entry) => lock_file
                .find_by_remote_config(config, remote_source)
                .unwrap_or(first_entry),
            None => {
                if mode == LockMode::Locked {
                    return Err(format!(
                        "provider '{}' is declared in .crn but missing from carina-providers.lock\n\
                         hint: running with --locked requires the lock to be committed up-to-date;\n\
                               re-run without --locked (or `{}`) to populate it.",
                        config.name(),
                        ProjectCommand::for_display_path("init --upgrade", project_dir.display())
                    ));
                }
                continue;
            }
        };

        match (config.revision(), config.version(), &lock_entry.kind) {
            // .crn has both revision and version (parser should reject this);
            // treat as accept and let the resolver surface its own error.
            (
                Some(_),
                Some(_),
                LockEntryKind::Version {
                    source: _,
                    version: _,
                    constraint: _,
                },
            )
            | (
                Some(_),
                Some(_),
                LockEntryKind::GithubRelease {
                    source: _,
                    version: _,
                    tag: _,
                    asset_id: _,
                    constraint: _,
                },
            )
            | (
                Some(_),
                Some(_),
                LockEntryKind::Revision {
                    source: _,
                    revision: _,
                    resolved_sha: _,
                    artifact_id: _,
                },
            )
            | (
                Some(_),
                Some(_),
                LockEntryKind::RegistryRevision {
                    source: _,
                    revision: _,
                    version: _,
                },
            )
            | (Some(_), Some(_), LockEntryKind::File { .. }) => {}
            // .crn revision — lock revision: must match literally.
            (
                Some(crn_rev),
                _,
                LockEntryKind::Revision {
                    source: _,
                    revision: locked_rev,
                    resolved_sha: _,
                    artifact_id: _,
                },
            ) => {
                if crn_rev != locked_rev {
                    return Err(mismatch_error(
                        config.name(),
                        &format!("revision = '{locked_rev}'"),
                        &format!("revision = '{crn_rev}'"),
                    ));
                }
            }
            // .crn revision — lock registry-revision: the locked branch must match.
            (
                Some(crn_rev),
                _,
                LockEntryKind::RegistryRevision {
                    source: _,
                    revision: locked_rev,
                    version: _,
                },
            ) => {
                if crn_rev != locked_rev {
                    return Err(mismatch_error(
                        config.name(),
                        &format!("revision = '{locked_rev}'"),
                        &format!("revision = '{crn_rev}'"),
                    ));
                }
            }
            // .crn revision — lock plain version (mode switched).
            (
                Some(crn_rev),
                _,
                LockEntryKind::Version {
                    source: _,
                    version: locked_ver,
                    constraint: _,
                },
            ) => {
                return Err(mismatch_error(
                    config.name(),
                    &format!("version  = '{locked_ver}'"),
                    &format!("revision = '{crn_rev}'"),
                ));
            }
            (
                Some(crn_rev),
                _,
                LockEntryKind::GithubRelease {
                    source: _,
                    version: locked_ver,
                    tag: locked_tag,
                    asset_id: _,
                    constraint: _,
                },
            ) => {
                return Err(mismatch_error(
                    config.name(),
                    &format!("version = '{locked_ver}', tag = '{locked_tag}'"),
                    &format!("revision = '{crn_rev}'"),
                ));
            }
            // .crn version constraint — lock version: constraint must still accept it.
            (
                None,
                Some(constraint),
                LockEntryKind::Version {
                    source: _,
                    version: locked_ver,
                    constraint: _,
                },
            ) => {
                if !constraint.matches(locked_ver).unwrap_or(false) {
                    return Err(mismatch_error(
                        config.name(),
                        &format!("version = '{locked_ver}'"),
                        &format!("constraint = '{}'", constraint.raw),
                    ));
                }
            }
            (
                None,
                Some(constraint),
                LockEntryKind::GithubRelease {
                    source: _,
                    version: locked_ver,
                    tag: _,
                    asset_id: _,
                    constraint: _,
                },
            ) => {
                if !constraint.req.matches(locked_ver) {
                    return Err(mismatch_error(
                        config.name(),
                        &format!("version = '{locked_ver}'"),
                        &format!("constraint = '{}'", constraint.raw),
                    ));
                }
            }
            // .crn version — lock revision (mode switched).
            (
                None,
                Some(constraint),
                LockEntryKind::Revision {
                    source: _,
                    revision: locked_rev,
                    resolved_sha: _,
                    artifact_id: _,
                },
            ) => {
                return Err(mismatch_error(
                    config.name(),
                    &format!("revision = '{locked_rev}'"),
                    &format!("version constraint = '{}'", constraint.raw),
                ));
            }
            // .crn version — lock registry revision (mode switched).
            (
                None,
                Some(constraint),
                LockEntryKind::RegistryRevision {
                    source: _,
                    revision: locked_rev,
                    version: _,
                },
            ) => {
                return Err(mismatch_error(
                    config.name(),
                    &format!("revision = '{locked_rev}'"),
                    &format!("constraint = '{}'", constraint.raw),
                ));
            }
            // No constraint and no revision in .crn: the user didn't pin
            // anything explicitly. That implies version mode (latest tag).
            // Any pre-existing lock entry must also be version mode — a
            // revision-mode entry was written under a `.crn` that had
            // `revision = '...'` and is now gone, which is still a mismatch.
            (
                None,
                None,
                LockEntryKind::RegistryRevision {
                    source: _,
                    revision: locked_rev,
                    version: _,
                },
            ) => {
                return Err(mismatch_error(
                    config.name(),
                    &format!("revision = '{locked_rev}'"),
                    "(no revision, no version constraint — version mode)",
                ));
            }
            (
                None,
                None,
                LockEntryKind::Version {
                    source: _,
                    version: _,
                    constraint: _,
                },
            ) => {}
            (
                None,
                None,
                LockEntryKind::GithubRelease {
                    source: _,
                    version: _,
                    tag: _,
                    asset_id: _,
                    constraint: _,
                },
            ) => {}
            (
                None,
                None,
                LockEntryKind::Revision {
                    source: _,
                    revision: locked_rev,
                    resolved_sha: _,
                    artifact_id: _,
                },
            ) => {
                return Err(mismatch_error(
                    config.name(),
                    &format!("revision = '{locked_rev}'"),
                    "(no revision, no version constraint — version mode)",
                ));
            }
            // .crn provider vs a file-mode lock entry: sources shouldn't match,
            // so this arm is effectively unreachable, but bail safely.
            (_, _, LockEntryKind::File { .. }) => {}
        }
    }

    Ok(())
}

fn mismatch_error(
    name: &str,
    lock_shape: &str,
    crn_shape: &str,
    project_dir: &ResolvedPath,
) -> String {
    format!(
        "lock file does not match providers.crn\n  \
         provider '{name}':\n    \
         providers.crn:  {crn_shape}\n    \
         lock:           {lock_shape}\n  \
         hint: run `{}` to resolve providers from the current\n        \
         configuration and rewrite carina-providers.lock",
        ProjectCommand::for_display_path("init --upgrade", project_dir.display())
    )
}

/// Resolve all configured provider sources.
pub fn resolve_all(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    providers: &[ProviderLoadingConfig],
    mode: LockMode,
) -> Result<HashMap<String, WasmArtifactPath>, ResolveAllError> {
    let github_http = UreqGithubHttp::default();
    let token_provider = EnvironmentGithubTokenProvider;
    let github = GithubApi::with_token_provider(&github_http, &token_provider);
    resolve_all_with_http(
        user_dirs,
        install_lock,
        providers,
        mode,
        &UreqRegistryHttp::default(),
        &github,
    )
}

/// Resolve providers and record or verify the egress declaration carried by
/// each exact installed artifact.
pub fn resolve_all_with_egress(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    providers: &[ProviderLoadingConfig],
    mode: LockMode,
    accepted_sources: &crate::AcceptedEgressSources,
    accepted_credentials: &crate::AcceptedCredentialSources,
) -> Result<HashMap<String, WasmArtifactPath>, ResolveAllError> {
    let github_http = UreqGithubHttp::default();
    let token_provider = EnvironmentGithubTokenProvider;
    let github = GithubApi::with_token_provider(&github_http, &token_provider);
    resolve_all_with_http_and_egress(
        user_dirs,
        install_lock,
        providers,
        mode,
        &UreqRegistryHttp::default(),
        &github,
        ResolveEgress::Initialize(accepted_sources, accepted_credentials),
    )
}

#[cfg(any(test, feature = "test-utils"))]
pub fn resolve_all_with_fixture_registry(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    providers: &[ProviderLoadingConfig],
    mode: LockMode,
    http: &FixtureRegistryHttp,
) -> Result<HashMap<String, WasmArtifactPath>, ResolveAllError> {
    let github_http = UreqGithubHttp::default();
    let token_provider = EnvironmentGithubTokenProvider;
    let github = GithubApi::with_token_provider(&github_http, &token_provider);
    resolve_all_with_http(user_dirs, install_lock, providers, mode, http, &github)
}

#[cfg(any(test, feature = "test-utils"))]
pub fn resolve_all_with_fixture_clients(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    providers: &[ProviderLoadingConfig],
    mode: LockMode,
    registry_http: &FixtureRegistryHttp,
    github_http: &FixtureGithubHttp,
) -> Result<HashMap<String, WasmArtifactPath>, ResolveAllError> {
    let github = GithubApi::new(github_http, None);
    resolve_all_with_http(
        user_dirs,
        install_lock,
        providers,
        mode,
        registry_http,
        &github,
    )
}

fn resolve_all_with_http<R, G>(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    providers: &[ProviderLoadingConfig],
    mode: LockMode,
    registry_http: &R,
    github: &GithubApi<'_, G>,
) -> Result<HashMap<String, WasmArtifactPath>, ResolveAllError>
where
    R: RegistryHttp,
    G: GithubHttp + ?Sized,
{
    resolve_all_with_http_and_egress(
        user_dirs,
        install_lock,
        providers,
        mode,
        registry_http,
        github,
        ResolveEgress::Skip,
    )
}

#[derive(Clone, Copy)]
enum ResolveEgress<'a> {
    Skip,
    Initialize(
        &'a crate::AcceptedEgressSources,
        &'a crate::AcceptedCredentialSources,
    ),
}

fn resolve_all_with_http_and_egress<R, G>(
    user_dirs: &UserDirs,
    install_lock: &ProviderInstallLock,
    providers: &[ProviderLoadingConfig],
    mode: LockMode,
    registry_http: &R,
    github: &GithubApi<'_, G>,
    egress: ResolveEgress<'_>,
) -> Result<HashMap<String, WasmArtifactPath>, ResolveAllError>
where
    R: RegistryHttp,
    G: GithubHttp + ?Sized,
{
    let base_dir = install_lock.project_dir();
    let mut lock_file = install_lock
        .load_lock_file_or_default()
        .map_err(|error| error.to_string())?;
    let previous_lock_file = lock_file.clone();

    // Fail before installing any provider artifact or rewriting the lock if it
    // disagrees with .crn.
    // Rewriting the lock requires `--upgrade`; `--locked` tightens this to
    // require every provider to be present in the lock too.
    check_lock_mismatch(providers, &lock_file, mode, base_dir)
        .map_err(ResolveAllError::LockMismatch)?;

    let mut resolved = HashMap::new();
    let mut initialized_egress = InitializedEgressDeclarations::default();
    let mut consent_declarations = Vec::new();

    for config in providers {
        let source = match config.source() {
            Some(source) => source,
            None => continue,
        };

        let artifact = resolve_config_with_clients(
            user_dirs,
            config,
            source,
            &mut lock_file,
            mode,
            registry_http,
            github,
        )?;

        let artifact_path = artifact.path().clone();
        match egress {
            ResolveEgress::Skip => {}
            ResolveEgress::Initialize(_, _) => {
                let installed = installed_provider_from_resolved(install_lock, config, artifact)?;
                let load = installed
                    .verified_load::<crate::CredentialSectionError>(user_dirs)
                    .map_err(|error| CredentialInitializationError::Artifact(Box::new(error)))?;
                let resolved_egress = resolved_egress_declaration(&installed, &load)?;
                let declaration =
                    crate::VerifiedCredentialDeclaration::read(&load).map_err(|error| {
                        CredentialInitializationError::Artifact(Box::new(
                            installed.with_load_error(error),
                        ))
                    })?;
                consent_declarations.push((resolved_egress, declaration, load.carina_rs_signed()));
            }
        }

        resolved.insert(config.name().to_owned(), artifact_path);
    }

    if let ResolveEgress::Initialize(accepted_egress, accepted_credentials) = egress {
        // Read every exact declaration before any prompt, including overlap notices.
        let declarations: Vec<_> = consent_declarations
            .iter()
            .map(|(_, declaration, _)| declaration.clone())
            .collect();
        for (resolved_egress, declaration, signed) in consent_declarations {
            initialize_resolved_egress(
                base_dir,
                resolved_egress,
                &previous_lock_file,
                &mut lock_file,
                mode,
                accepted_egress,
                &mut initialized_egress,
            )?;
            initialize_credentials(
                base_dir,
                declaration,
                signed,
                &previous_lock_file,
                &mut lock_file,
                mode,
                accepted_credentials,
                &declarations,
            )?;
        }
    }

    if !resolved.is_empty() {
        lock_file
            .save()
            .map_err(|e| format!("Failed to save carina-providers.lock: {e}"))?;
    }

    Ok(resolved)
}

#[allow(clippy::too_many_arguments)] // Retain the concrete declaration, signature and lock evidence alongside overlap descriptions.
fn initialize_credentials(
    project: &ResolvedPath,
    declaration: crate::VerifiedCredentialDeclaration,
    signed: Option<crate::CarinaRsSigned>,
    previous: &LockFile,
    lock: &mut LockFile,
    mode: LockMode,
    accepted: &crate::AcceptedCredentialSources,
    declarations: &[crate::VerifiedCredentialDeclaration],
) -> Result<(), ResolveAllError> {
    let locked = lock.locked_credentials(&declaration, project);
    let existing = crate::ConsentedCredentialNames::from_lock(
        locked.as_ref(),
        declaration.clone(),
        signed.clone(),
    );
    if mode == LockMode::Locked {
        existing.map_err(CredentialInitializationError::LockedConsent)?;
        return Ok(());
    }
    let previous = previous.credential_record_for_display(declaration.source(), project);
    if declaration.attributes().is_empty() {
        if previous.is_some() {
            print_credential_change(&declaration, previous, declarations);
        }
        let names = crate::ConsentedCredentialNames::from_lock(None, declaration, None)
            .map_err(CredentialInitializationError::Consent)?;
        lock.record_credentials(&names, project)
            .map_err(CredentialInitializationError::Consent)?;
        return Ok(());
    }
    if let Ok(names) = existing {
        lock.record_credentials(&names, project)
            .map_err(CredentialInitializationError::Consent)?;
        return Ok(());
    }
    print_credential_change(&declaration, previous, declarations);
    let names = if let Some(signed) = signed {
        let record = crate::CredentialLockRecord::record_signed(&declaration, &signed)
            .map_err(CredentialInitializationError::Consent)?;
        let entry = lock
            .find_by_verified_artifact(declaration.source(), declaration.sha256().as_str(), project)
            .ok_or(CredentialInitializationError::Consent(
                crate::CredentialConsentError::DeclarationMismatch,
            ))?;
        lock.credentials
            .insert(EgressArtifactKey::from_entry(entry), record);
        let locked = lock.locked_credentials(&declaration, project);
        crate::ConsentedCredentialNames::from_lock(locked.as_ref(), declaration, Some(signed))
            .map_err(CredentialInitializationError::Consent)?
    } else {
        let given = if let Some(given) = accepted.accepts(&declaration) {
            given
        } else {
            if !io::stdin().is_terminal() {
                return Err(CredentialInitializationError::NonInteractive(
                    declaration.source().clone(),
                )
                .into());
            }
            crate::credentials::prompt_for_consent(
                &declaration,
                &mut io::stdin().lock(),
                &mut io::stdout().lock(),
            )
            .map_err(CredentialInitializationError::Prompt)?
            .ok_or_else(|| CredentialInitializationError::Refused(declaration.source().clone()))?
        };
        crate::ConsentedCredentialNames::granted(declaration, given)
            .map_err(CredentialInitializationError::Consent)?
    };
    lock.record_credentials(&names, project)
        .map_err(CredentialInitializationError::Consent)?;
    Ok(())
}

fn print_credential_change(
    declaration: &crate::VerifiedCredentialDeclaration,
    previous: Option<&crate::CredentialLockRecord>,
    declarations: &[crate::VerifiedCredentialDeclaration],
) {
    use carina_core::provider_source::display_untrusted;
    let source = declaration.source();
    if let Some(previous) = previous {
        println!("Provider source {source}: credential variables changed");
        let names: BTreeSet<_> = previous
            .attributes()
            .keys()
            .chain(declaration.attributes().keys())
            .collect();
        for attribute in names {
            let old = previous
                .attributes()
                .get(attribute)
                .map(|names| names.join(", "))
                .unwrap_or_default();
            let new = declaration
                .attributes()
                .get(attribute)
                .map(|names| names.join(", "))
                .unwrap_or_default();
            if old != new {
                println!(
                    "  {}: {} -> {}",
                    display_untrusted(attribute),
                    display_untrusted(&old),
                    display_untrusted(&new)
                );
            }
        }
    }
    if declaration.attributes().is_empty() {
        return;
    }
    println!("Provider source {source} reads these environment variables as secret configuration:");
    for (attribute, names) in declaration.attributes() {
        let names = names
            .iter()
            .map(|name| {
                let others: BTreeSet<_> = declarations
                    .iter()
                    .filter(|other| {
                        other.source() != source
                            && other
                                .attributes()
                                .values()
                                .any(|names| names.contains(name))
                    })
                    .map(|other| other.source().to_string())
                    .collect();
                if others.is_empty() {
                    display_untrusted(name).to_string()
                } else {
                    format!(
                        "{}   (also read by {})",
                        display_untrusted(name),
                        others.into_iter().collect::<Vec<_>>().join(", ")
                    )
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!("  {}: {}", display_untrusted(attribute), names);
    }
}

struct ResolvedEgressDeclaration {
    declaration: crate::VerifiedEgressDeclaration,
    signed: Option<crate::CarinaRsSigned>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EgressDeclarationKey {
    source: crate::CanonicalSource,
    patterns: Vec<String>,
}

impl From<&crate::VerifiedEgressDeclaration> for EgressDeclarationKey {
    fn from(declaration: &crate::VerifiedEgressDeclaration) -> Self {
        Self {
            source: declaration.source().clone(),
            patterns: declaration
                .patterns()
                .iter()
                .map(ToString::to_string)
                .collect(),
        }
    }
}

#[derive(Default)]
struct InitializedEgressDeclarations {
    explicit: HashMap<EgressDeclarationKey, crate::ExplicitConsent>,
}

fn resolved_egress_declaration(
    installed: &InstalledProvider,
    load: &VerifiedLoad,
) -> Result<ResolvedEgressDeclaration, ResolveAllError> {
    let declaration = crate::VerifiedEgressDeclaration::read(load).map_err(|source| {
        EgressInitializationError::Artifact(Box::new(installed.with_load_error(source)))
    })?;
    Ok(ResolvedEgressDeclaration {
        declaration,
        signed: load.carina_rs_signed(),
    })
}

fn initialize_resolved_egress(
    base_dir: &ResolvedPath,
    resolved: ResolvedEgressDeclaration,
    previous_lock_file: &LockFile,
    lock_file: &mut LockFile,
    mode: LockMode,
    accepted_sources: &crate::AcceptedEgressSources,
    initialized: &mut InitializedEgressDeclarations,
) -> Result<(), ResolveAllError> {
    initialize_resolved_egress_with(
        base_dir,
        resolved,
        previous_lock_file,
        lock_file,
        mode,
        initialized,
        &mut |source| explicit_consent_given(source, accepted_sources),
    )
}

fn initialize_resolved_egress_with(
    base_dir: &ResolvedPath,
    resolved: ResolvedEgressDeclaration,
    previous_lock_file: &LockFile,
    lock_file: &mut LockFile,
    mode: LockMode,
    initialized: &mut InitializedEgressDeclarations,
    consent_given: &mut impl FnMut(
        &crate::CanonicalSource,
    ) -> Result<crate::egress::ConsentGiven, ResolveAllError>,
) -> Result<(), ResolveAllError> {
    let ResolvedEgressDeclaration {
        declaration,
        signed,
    } = resolved;

    if mode == LockMode::Locked {
        let locked = lock_file.locked_egress(&declaration, base_dir);
        crate::ConsentedEgress::from_lock(locked.as_ref(), declaration, signed)
            .map_err(EgressInitializationError::LockedConsent)?;
        return Ok(());
    }

    let previous_record = previous_lock_file
        .egress_record_for_display(declaration.source(), base_dir)
        .cloned();

    if declaration.patterns().is_empty() {
        if previous_record.is_some() {
            print_egress_change(declaration.source(), previous_record.as_ref(), &declaration);
        }
        lock_file
            .clear_empty_egress_declaration(declaration, base_dir)
            .map_err(EgressInitializationError::Consent)?;
        return Ok(());
    }

    if let Some(signed) = signed {
        match previous_record
            .as_ref()
            .and_then(crate::EgressLockRecord::hosts)
        {
            Some(previous) if previous == declaration.patterns() => println!(
                "Provider source {}: egress hosts unchanged",
                declaration.source()
            ),
            Some(_) | None => {
                print_egress_change(declaration.source(), previous_record.as_ref(), &declaration);
            }
        }
        lock_file
            .record_egress_consent(
                &declaration,
                crate::EgressConsent::CarinaRsSigned(signed),
                base_dir,
            )
            .map_err(EgressInitializationError::Consent)?;
        return Ok(());
    }

    let declaration_key = EgressDeclarationKey::from(&declaration);
    if let Some(consent) = initialized.explicit.get(&declaration_key).cloned() {
        lock_file
            .record_egress_consent(
                &declaration,
                crate::EgressConsent::Explicit(consent),
                base_dir,
            )
            .map_err(EgressInitializationError::Consent)?;
        return Ok(());
    }

    if let Some(previous) =
        previous_lock_file.explicit_egress_for_carry_over(&declaration, base_dir)
        && let Some(explicit) = previous.explicit_consent()
        && let Ok(carried) = crate::ExplicitConsent::carry_over(explicit, &declaration)
    {
        println!(
            "Provider source {}: egress hosts unchanged",
            declaration.source()
        );
        lock_file
            .record_egress_consent(
                &declaration,
                crate::EgressConsent::Explicit(carried.clone()),
                base_dir,
            )
            .map_err(EgressInitializationError::Consent)?;
        initialized.explicit.insert(declaration_key, carried);
        return Ok(());
    }

    print_egress_change(declaration.source(), previous_record.as_ref(), &declaration);
    let given = consent_given(declaration.source())?;
    let consent = crate::ExplicitConsent::granted(&declaration, given);
    lock_file
        .record_egress_consent(
            &declaration,
            crate::EgressConsent::Explicit(consent.clone()),
            base_dir,
        )
        .map_err(EgressInitializationError::Consent)?;
    initialized.explicit.insert(declaration_key, consent);
    Ok(())
}

fn explicit_consent_given(
    source: &crate::CanonicalSource,
    accepted_sources: &crate::AcceptedEgressSources,
) -> Result<crate::egress::ConsentGiven, ResolveAllError> {
    if let Some(given) = accepted_sources.accepts(source) {
        return Ok(given);
    }
    if !io::stdin().is_terminal() {
        return Err(EgressInitializationError::NonInteractive {
            source: source.clone(),
        }
        .into());
    }
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    crate::egress::prompt_for_explicit_consent(source, &mut input, &mut output)
        .map_err(EgressInitializationError::Prompt)?
        .ok_or_else(|| {
            EgressInitializationError::Refused {
                source: source.clone(),
            }
            .into()
        })
}

fn installed_provider_from_resolved(
    install_lock: &ProviderInstallLock,
    config: &ProviderLoadingConfig,
    artifact: ResolvedProviderArtifact,
) -> Result<InstalledProvider, ResolveAllError> {
    let base_dir = install_lock.project_dir();
    match artifact {
        ResolvedProviderArtifact::File {
            path: artifact_path,
            source: file_source,
        } => InstalledProvider::file_source_at(
            artifact_path.clone(),
            config.name().to_owned(),
            file_source,
            base_dir,
            &install_lock
                .project_artifact(&artifact_path)
                .map_err(|error| ResolveAllError::Other(error.to_string()))?,
        )
        .map_err(ResolveAllError::Other),
        ResolvedProviderArtifact::Remote(verified) => Ok(InstalledProvider::from_verified(
            *verified,
            config.name().to_owned(),
        )),
    }
}

fn print_egress_change(
    source: &crate::CanonicalSource,
    previous: Option<&crate::EgressLockRecord>,
    declaration: &crate::VerifiedEgressDeclaration,
) {
    match previous.and_then(|previous| previous.hosts()) {
        Some(previous) if previous != declaration.patterns() => {
            println!("Provider source {source}: egress hosts changed");
            for pattern in declaration.patterns().difference(previous) {
                println!("{}", egress_diff_line('+', pattern));
            }
            for pattern in previous.difference(declaration.patterns()) {
                println!("{}", egress_diff_line('-', pattern));
            }
        }
        Some(_) => {
            println!("Provider source {source}: explicit egress consent is required");
            print_egress_declaration(declaration.patterns());
        }
        None if previous.is_some() => {
            println!(
                "Provider source {source}: locked egress record is invalid; explicit egress consent is required"
            );
            print_egress_declaration(declaration.patterns());
        }
        None => {
            println!("Provider source {source} declares these egress hosts:");
            print_egress_declaration(declaration.patterns());
        }
    }
    print_any_depth_warning(declaration.patterns());
}

fn egress_diff_line(sign: char, pattern: &crate::HostPattern) -> String {
    if pattern.is_any_depth() {
        format!("  {sign} {pattern}  [ANY DEPTH — review carefully]")
    } else {
        format!("  {sign} {pattern}")
    }
}

fn print_egress_declaration(patterns: &BTreeSet<crate::HostPattern>) {
    let any_depth = patterns
        .iter()
        .filter(|pattern| pattern.is_any_depth())
        .collect::<Vec<_>>();
    if !any_depth.is_empty() {
        println!("  ANY DEPTH (review carefully):");
        for pattern in any_depth {
            println!("    {pattern}");
        }
    }
    let other = patterns
        .iter()
        .filter(|pattern| !pattern.is_any_depth())
        .collect::<Vec<_>>();
    if !other.is_empty() {
        println!("  Exact or one-label hosts:");
        for pattern in other {
            println!("    {pattern}");
        }
    }
    if patterns.is_empty() {
        println!("  (no hostname egress)");
    }
}

fn print_any_depth_warning(patterns: &BTreeSet<crate::HostPattern>) {
    if patterns.iter().any(|pattern| pattern.is_any_depth()) {
        println!(
            "  A **. pattern allows the provider to reach a host at any depth below that suffix."
        );
    }
}

/// Validate that locked provider versions still satisfy the configured constraints.
///
/// Called before plan/apply to catch cases where the lock file and constraints have
/// drifted out of sync (e.g., the user tightened a constraint after last `carina init`).
pub fn validate_lock_constraints(
    base_dir: &ResolvedPath,
    providers: &[ProviderLoadingConfig],
) -> Result<(), LockConstraintError> {
    let lock_file = match LockFile::load(base_dir)? {
        Some(lf) => lf,
        None => return Ok(()),
    };

    for config in providers {
        let remote_source = match config.source() {
            Some(ProviderSource::Remote(source)) => source,
            Some(ProviderSource::File(_)) | None => continue,
        };
        let source_key = remote_source.source_key();

        let lock_entry = lock_file
            .find_by_source_key(&source_key)
            .map(|first_entry| {
                lock_file
                    .find_by_remote_config(config, remote_source)
                    .unwrap_or(first_entry)
            });

        // Revision-based providers do not use semver constraints.
        if config.revision().is_some() {
            continue;
        }

        let constraint = match config.version() {
            Some(c) => c,
            None => continue,
        };

        if let Some(lock_entry) = lock_entry {
            let locked_version = match &lock_entry.kind {
                LockEntryKind::Version {
                    source: _,
                    version,
                    constraint: _,
                } => Some(version.clone()),
                LockEntryKind::GithubRelease {
                    source: _,
                    version,
                    tag: _,
                    asset_id: _,
                    constraint: _,
                } => Some(version.to_string()),
                LockEntryKind::Revision {
                    source: _,
                    revision: _,
                    resolved_sha: _,
                    artifact_id: _,
                }
                | LockEntryKind::RegistryRevision {
                    source: _,
                    revision: _,
                    version: _,
                }
                | LockEntryKind::File { .. } => None,
            };
            if let Some(version) = locked_version
                && !constraint.matches(&version).unwrap_or(false)
            {
                return Err(LockConstraintError::ConstraintMismatch {
                    provider: config.name().to_owned(),
                    locked_version: version,
                    constraint: constraint.raw.clone(),
                    project_dir: base_dir.source_label(),
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use carina_core::parser::ProviderConfig;

    fn loading_configs(configs: &[ProviderConfig]) -> Vec<ProviderLoadingConfig> {
        configs
            .iter()
            .map(ProviderConfig::loading_projection)
            .collect()
    }

    fn test_file_source(value: &str) -> carina_core::provider_source::FileSource {
        use carina_core::provider_source::ProviderSource;
        let ProviderSource::File(source) = value.parse().unwrap() else {
            panic!("expected file source: {value}");
        };
        source
    }

    use super::*;
    use crate::github::{FixtureGithubHttp, GithubApi, GithubHttp, GithubTokenProvider};
    use crate::github_location::ReleaseTag;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use futures::executor::block_on;

    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingGithubTokenProvider {
        calls: AtomicUsize,
    }

    impl GithubTokenProvider for CountingGithubTokenProvider {
        fn get_github_token(&self) -> Result<String, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("lazy-production-token".into())
        }
    }

    const SIGNED_FIXTURE_ARTIFACT: &[u8] = include_bytes!("signing/testdata/a.txt");
    const SIGNED_FIXTURE_BUNDLE: &[u8] = include_bytes!("signing/testdata/bundle.sigstore.json");
    const SIGNED_FIXTURE_IDENTITY: &str = "https://github.com/sigstore-conformance/extremely-dangerous-public-oidc-beacon/.github/workflows/extremely-dangerous-oidc-beacon.yml@refs/heads/main";
    const SIGNED_FIXTURE_WORKFLOW: &str = "https://github.com/sigstore-conformance/extremely-dangerous-public-oidc-beacon/.github/workflows/extremely-dangerous-oidc-beacon.yml";
    const SIGNED_FIXTURE_ISSUER: &str = "https://token.actions.githubusercontent.com";
    const SIGNED_FIXTURE_BUNDLE_URL: &str = "https://downloads.example.test/aws.sigstore.json";
    const SIGNED_FIXTURE_VERSION: &str = "0.0.0-main.1";
    const SIGNED_FIXTURE_DOWNLOAD_URL: &str =
        "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.0.0-main.1/download";
    const REGISTRY_VERSIONS_URL: &str =
        "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions";
    const REGISTRY_DOWNLOAD_URL: &str =
        "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download";
    const CAPTURED_AWS_STABLE_VERSION: &str = "0.7.0";
    const CAPTURED_AWS_PRERELEASE_VERSION: &str = "0.0.0-main.630.1.g12ec945";
    const CAPTURED_AWS_LISTING: &[u8] =
        include_bytes!("signing/testdata/issue-3928/aws-versions.json");
    const CAPTURED_AWS_STABLE_BUNDLE: &[u8] =
        include_bytes!("signing/testdata/issue-3928/aws-0.7.0/bundle.sigstore.json");
    const CAPTURED_AWS_PRERELEASE_DOWNLOAD: &[u8] =
        include_bytes!("signing/testdata/issue-3928/aws-0.0.0-main.630.1.g12ec945/download.json");
    const CAPTURED_AWS_PRERELEASE_BUNDLE: &[u8] = include_bytes!(
        "signing/testdata/issue-3928/aws-0.0.0-main.630.1.g12ec945/bundle.sigstore.json"
    );
    const CAPTURED_AWSCC_STABLE_BUNDLE: &[u8] =
        include_bytes!("signing/testdata/issue-3928/awscc-0.7.0/bundle.sigstore.json");

    fn provider_source(source: &str) -> RemoteSource {
        match source.parse::<ProviderSource>().unwrap() {
            ProviderSource::Remote(source) => source,
            ProviderSource::File(_) => panic!("expected remote source: {source}"),
        }
    }

    fn source_key(source: &str) -> RemoteSourceKey {
        provider_source(source).source_key()
    }

    const TEST_COMMIT_SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";

    fn commit_sha(value: &str) -> CommitSha {
        CommitSha::new(value.to_string()).expect("test commit SHA must be canonical")
    }

    fn artifact_id(value: u64) -> ArtifactId {
        ArtifactId::from_lock(value)
    }

    #[test]
    fn github_release_lock_rejects_version_that_does_not_match_tag() {
        let error = LockFile::parse_toml_str(
            r#"version = 6

[[provider]]
name = "widget"
source = "github.com/acme/widget"
mode = "release"
version = "1.0.0"
tag = "v2.0.0"
asset_id = 42
sha256 = "abc"
"#,
            Path::new("carina-providers.lock"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
        .expect_err("a release lock version must be derived from its exact tag");

        assert!(matches!(
            &error,
            LockFileError::InvalidGithubReleasePin {
                path: _,
                source,
                version,
                tag,
            } if source == "github.com/acme/widget"
                && version == "1.0.0"
                && tag.as_str() == "v2.0.0"
        ));
        assert!(error.to_string().contains("v2.0.0"), "{error}");
        assert!(error.to_string().contains("1.0.0"), "{error}");
    }

    #[test]
    fn github_release_lock_rejects_injected_version_tag_and_asset_id() {
        let assert_rejected = |field: &str, version: &str, tag: &str, asset_id: &str| {
            let content = format!(
                r#"version = 6

[[provider]]
name = "widget"
source = "github.com/acme/widget"
mode = "release"
version = {version}
tag = {tag}
asset_id = {asset_id}
sha256 = "abc"
"#
            );

            let error = LockFile::parse_toml_str(
                &content,
                Path::new("carina-providers.lock"),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            )
            .expect_err("injected release coordinates must fail typed lock loading");

            assert!(
                matches!(error, LockFileError::Parse { .. }),
                "{field}: {error}"
            );
        };

        for field in ["version", "tag"] {
            for injection in ["%2e%2e", "..", "/", "?", "#", "%2F", " ", ""] {
                let injected = format!("{injection:?}");
                if field == "version" {
                    assert_rejected(field, &injected, "\"v1.0.0\"", "42");
                } else {
                    assert_rejected(field, "\"1.0.0\"", &injected, "42");
                }
            }
        }
        assert_rejected("asset_id", "\"1.0.0\"", "\"v1.0.0\"", "\"%2F\"");
    }

    fn github_source(source: &str) -> GithubSource {
        match provider_source(source) {
            RemoteSource::GithubDirect(source) => source,
            RemoteSource::Registry(_) => panic!("expected GitHub source: {source}"),
        }
    }

    fn resolved_github_release(source: &GithubSource, version: &str) -> ResolvedGithubRelease {
        let release = GithubRelease::from_api(crate::github::GithubReleaseResponse {
            tag_name: format!("v{version}"),
            draft: false,
            prerelease: !Version::parse(version).unwrap().pre.is_empty(),
            assets: vec![crate::github::GithubAssetResponse {
                id: 42,
                name: "provider.wasm".into(),
            }],
        })
        .unwrap();
        ResolvedGithubRelease::from_selected_release(RepoSlug::try_from(source).unwrap(), release)
            .unwrap()
    }

    fn release_asset_id(id: u64) -> AssetId {
        AssetId::from_lock(id)
    }

    fn github_asset_url(source: &str, asset_id: u64) -> String {
        let source = github_source(source);
        RepoSlug::try_from(&source)
            .unwrap()
            .release_asset_url(AssetId::from_lock(asset_id))
            .unwrap()
            .to_string()
    }

    fn github_release_by_tag_url(source: &str, tag: &str) -> String {
        let repo = RepoSlug::try_from(&github_source(source)).unwrap();
        repo.release_by_tag_url(&ReleaseTag::from_lock(tag.into()))
            .unwrap()
            .to_string()
    }

    fn assert_locked_github_release_rejected_without_writes(
        release: serde_json::Value,
        expected_error: &str,
    ) {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let tag = "v0.1.0";
        let locked_bytes = b"locked provider bytes";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(tag.into()),
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: sha256_bytes(locked_bytes),
            registry: None,
        });
        let lock_path = provider_lock_path(project.path());
        lock.save(&lock_path).unwrap();
        let lock_before = fs::read(&lock_path).unwrap();
        let global_before = snapshot_tree(global);
        let trust_before = snapshot_tree(trust);
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        let global_wasm = global_cache_path_wasm(&user_dirs, &source_key(source), version).unwrap();
        let release_url = github_release_by_tag_url(source, tag);
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default()
            .json(&release_url, serde_json::to_vec(&release).unwrap())
            .bytes(&asset_url, locked_bytes);
        let github = GithubApi::new(&github_http, None);

        let error = resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[versioned_config(source, "^0.1")]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .expect_err("an unverified locked release asset must be rejected");

        assert!(error.contains(expected_error), "{error}");
        assert_eq!(
            error.matches(tag).count(),
            1,
            "release tag should not be repeated by nested error context: {error}"
        );
        assert_eq!(fs::read(&lock_path).unwrap(), lock_before);
        assert!(!project_wasm.exists(), "project cache must stay untouched");
        assert!(
            !project_wasm.parent().unwrap().exists(),
            "project cache directory must not be created"
        );
        assert!(
            !global_wasm.as_path().exists(),
            "global cache must stay untouched"
        );
        assert_eq!(snapshot_tree(global), global_before);
        assert_eq!(snapshot_tree(trust), trust_before);
        assert_eq!(github_http.requested_urls(), [release_url]);
    }

    fn resolve_github_provider_with_client<G: GithubHttp + ?Sized>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        source: &str,
        version: &str,
        name: &str,
        lock_file: &mut LockFile,
        github: &GithubApi<'_, G>,
    ) -> Result<WasmArtifactPath, String> {
        resolve_github_provider_with_client_in(
            user_dirs, base_dir, source, version, name, lock_file, github,
        )
    }

    fn resolve_github_provider_with_client_in<G: GithubHttp + ?Sized>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        source: &str,
        version: &str,
        name: &str,
        lock_file: &mut LockFile,
        github: &GithubApi<'_, G>,
    ) -> Result<WasmArtifactPath, String> {
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base_dir).unwrap())
                .unwrap();
        with_guarded_lock_file(&install_lock, lock_file, |lock_file| {
            let source = github_source(source);
            super::resolve_github_provider_with_clients(
                user_dirs,
                &source,
                &resolved_github_release(&source, version),
                None,
                name,
                lock_file,
                github,
            )
            .map(|artifact| artifact.path().clone())
        })
    }

    fn registry_source(source: &str) -> RegistrySource {
        match provider_source(source) {
            RemoteSource::Registry(source) => source,
            RemoteSource::GithubDirect(_) => panic!("expected registry source: {source}"),
        }
    }

    fn with_guarded_lock_file<T>(
        install_lock: &ProviderInstallLock,
        lock_file: &mut LockFile,
        operation: impl FnOnce(&mut GuardedLockFile<'_>) -> T,
    ) -> T {
        let mut guarded = install_lock.guard_lock_file_for_test(std::mem::take(lock_file));
        let result = operation(&mut guarded);
        *lock_file = guarded.into_lock_file_for_test();
        result
    }

    fn resolve_provider_with_http<H: RegistryHttp>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        source: &RemoteSource,
        version: &str,
        name: &str,
        lock_file: &mut LockFile,
        http: &H,
    ) -> Result<WasmArtifactPath, String> {
        resolve_provider_with_http_in(user_dirs, base_dir, source, version, name, lock_file, http)
    }

    fn resolve_provider_with_http_in<H: RegistryHttp>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        source: &RemoteSource,
        version: &str,
        name: &str,
        lock_file: &mut LockFile,
        http: &H,
    ) -> Result<WasmArtifactPath, String> {
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base_dir).unwrap())
                .unwrap();
        with_guarded_lock_file(&install_lock, lock_file, |lock_file| match source {
            RemoteSource::Registry(source) => super::resolve_registry_provider_with_http(
                user_dirs,
                source,
                &source.source_key(),
                version,
                name,
                lock_file,
                http,
            ),
            RemoteSource::GithubDirect(source) => {
                let github_http = FixtureGithubHttp::default();
                let github = GithubApi::new(&github_http, None);
                super::resolve_github_provider_with_clients(
                    user_dirs,
                    source,
                    &resolved_github_release(source, version),
                    None,
                    name,
                    lock_file,
                    &github,
                )
            }
        })
        .map(|artifact| artifact.path().clone())
    }

    fn resolve_single_config_with_http<H: RegistryHttp>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        config: &ProviderLoadingConfig,
        http: &H,
    ) -> Result<WasmArtifactPath, String> {
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base_dir).unwrap())
                .unwrap();
        let github_http = FixtureGithubHttp::default();
        let github = GithubApi::new(&github_http, None);
        let mut lock_file = install_lock
            .load_lock_file_or_default()
            .map_err(|error| error.to_string())?;
        let source = config
            .source()
            .ok_or_else(|| format!("Provider '{}' has no source", config.name()))?;
        let path = super::resolve_config_with_clients(
            user_dirs,
            config,
            source,
            &mut lock_file,
            LockMode::Normal,
            http,
            &github,
        )?;
        lock_file
            .save()
            .map_err(|error| format!("Failed to save carina-providers.lock: {error}"))?;
        Ok(path.into_path())
    }

    fn resolve_all_with_http<H: RegistryHttp>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        providers: &[ProviderLoadingConfig],
        mode: LockMode,
        http: &H,
    ) -> Result<HashMap<String, WasmArtifactPath>, String> {
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base_dir).unwrap())
                .unwrap();
        let github_http = FixtureGithubHttp::default();
        let github = GithubApi::new(&github_http, None);
        super::resolve_all_with_http(user_dirs, &install_lock, providers, mode, http, &github)
            .map_err(|error| error.to_string())
    }

    fn resolve_all_with_github<R: RegistryHttp, G: GithubHttp + ?Sized>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        providers: &[ProviderLoadingConfig],
        mode: LockMode,
        registry_http: &R,
        github: &GithubApi<'_, G>,
    ) -> Result<HashMap<String, WasmArtifactPath>, String> {
        resolve_all_with_github_in(user_dirs, base_dir, providers, mode, registry_http, github)
    }

    fn resolve_all_with_github_in<R: RegistryHttp, G: GithubHttp + ?Sized>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        providers: &[ProviderLoadingConfig],
        mode: LockMode,
        registry_http: &R,
        github: &GithubApi<'_, G>,
    ) -> Result<HashMap<String, WasmArtifactPath>, String> {
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base_dir).unwrap())
                .unwrap();
        super::resolve_all_with_http(
            user_dirs,
            &install_lock,
            providers,
            mode,
            registry_http,
            github,
        )
        .map_err(|error| error.to_string())
    }

    // This test adapter mirrors the resolver entry point while adding the
    // project path needed to acquire its real install lock.
    #[allow(clippy::too_many_arguments)]
    fn resolve_registry_revision_with_http<H: RegistryHttp>(
        user_dirs: &UserDirs,
        base_dir: &Path,
        source: &RegistrySource,
        revision: &str,
        name: &str,
        lock_file: &mut LockFile,
        mode: LockMode,
        http: &H,
    ) -> Result<WasmArtifactPath, String> {
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base_dir).unwrap())
                .unwrap();
        with_guarded_lock_file(&install_lock, lock_file, |lock_file| {
            super::resolve_registry_revision_with_http(
                user_dirs, source, revision, name, lock_file, mode, http,
            )
            .map(|artifact| artifact.path().clone())
        })
    }

    // This test adapter mirrors the resolver entry point while adding the
    // project path needed to acquire its real install lock.
    fn resolve_registry_version_with_http<H: RegistryHttp>(
        base_dir: &Path,
        source: &RegistrySource,
        source_key: &RemoteSourceKey,
        provider_name: &str,
        constraint: Option<&VersionConstraint>,
        lock_file: &mut LockFile,
        http: &H,
    ) -> Result<String, String> {
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base_dir).unwrap())
                .unwrap();
        with_guarded_lock_file(&install_lock, lock_file, |lock_file| {
            super::resolve_registry_version_with_http(
                source,
                source_key,
                provider_name,
                constraint,
                lock_file,
                http,
            )
        })
    }

    fn captured_listing(raw: &[u8]) -> Vec<u8> {
        let mut listing: serde_json::Value = serde_json::from_slice(raw).unwrap();
        listing["valid_until"] = serde_json::json!("2999-01-01T00:00:00Z");
        serde_json::to_vec(&listing).unwrap()
    }

    fn captured_registry_base(listing: impl AsRef<[u8]>) -> FixtureRegistryHttp {
        FixtureRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(REGISTRY_VERSIONS_URL, listing)
    }

    fn captured_identity(bundle: &[u8]) -> signing::VerifiedSignerIdentity {
        signing::extract_signer_identity_from_bundle_for_test(bundle).unwrap()
    }

    fn resolve_registry<H: RegistryHttp>(
        source: &RegistrySource,
        existing_host: Option<&RegistryHostLock>,
        http: &H,
    ) -> Result<ResolvedRegistry, String> {
        super::resolve_registry(
            source,
            existing_host,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            http,
        )
    }

    fn check_lock_mismatch(
        providers: &[ProviderLoadingConfig],
        lock_file: &LockFile,
        mode: LockMode,
    ) -> Result<(), String> {
        super::check_lock_mismatch(
            providers,
            lock_file,
            mode,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
    }

    fn resolve_api_base_url_for_host(hostname: &str, providers_v1: &str) -> Result<String, String> {
        let discovery_url = registry_discovery_url(hostname)?;
        resolve_api_base_url(&discovery_url, providers_v1)
    }

    struct LockFileRenameHookGuard;

    impl Drop for LockFileRenameHookGuard {
        fn drop(&mut self) {
            LOCK_FILE_RENAME_HOOK.with(|hook| {
                hook.borrow_mut().take();
            });
        }
    }

    fn with_lock_file_rename_hook<T>(
        rename: impl FnOnce(&mut carina_core::paths::StagedFile, &ResolvedPath) -> io::Result<()>
        + 'static,
        operation: impl FnOnce() -> T,
    ) -> T {
        LOCK_FILE_RENAME_HOOK.with(|hook| {
            let mut hook = hook.borrow_mut();
            assert!(hook.is_none(), "lock-file rename hook is already installed");
            *hook = Some(Box::new(rename));
        });
        let _guard = LockFileRenameHookGuard;

        let result = operation();
        let hook_was_consumed = LOCK_FILE_RENAME_HOOK.with(|hook| hook.borrow().is_none());
        assert!(
            hook_was_consumed,
            "lock-file save returned before reaching the rename hook"
        );
        result
    }

    fn signature_pin(repository_id: &str, issuer: &str) -> RegistrySignatureProtection {
        RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
            source: SourcePin {
                oidc_issuer: issuer.into(),
                repository_owner_id: "owner".into(),
                repository_id: repository_id.into(),
            },
            workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
        }))
    }

    fn signed_fixture_pin() -> RegistrySignatureProtection {
        RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
            source: SourcePin {
                oidc_issuer: SIGNED_FIXTURE_ISSUER.into(),
                repository_owner_id: "131804563".into(),
                repository_id: "632596897".into(),
            },
            workflows: WorkflowPins::Prerelease(WorkflowPin(SIGNED_FIXTURE_WORKFLOW.into())),
        }))
    }

    fn verified_signer(
        san: &str,
        issuer: &str,
        owner_id: &str,
        repository_id: &str,
        source_ref: &str,
        workflow: &str,
    ) -> signing::VerifiedSignerIdentity {
        signing::VerifiedSignerIdentity::for_test(
            san,
            issuer,
            owner_id,
            repository_id,
            source_ref,
            workflow,
            Some("12ec945ec6ea2fb89bff8857e2a06dc54c933700"),
        )
    }

    #[test]
    fn signer_decision_enforces_the_exact_stable_ref_including_build_metadata() {
        let identity = verified_signer(
            "https://example.test/release.yml@refs/tags/v1.2.3+build.7",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/tags/v1.2.3+build.7",
            "https://example.test/release.yml",
        );
        let version = ListedVersion::parse("1.2.3+build.7").unwrap();

        let accepted = decide_signer(&SignerPinState::Unpinned, &identity, &version).unwrap();

        assert_eq!(accepted.transition, SignerTransition::FirstContact);
        assert!(matches!(
            accepted.next,
            SignerPinState::Current(CurrentSignerPins {
                workflows: WorkflowPins::Stable(_),
                ..
            })
        ));
    }

    #[test]
    fn signer_decision_rejects_stable_refs_without_v_or_with_rc_tag() {
        let version = ListedVersion::parse("1.2.3").unwrap();
        for source_ref in ["refs/tags/1.2.3", "refs/tags/v1.2.3-rc.1"] {
            let identity = verified_signer(
                "https://example.test/release.yml",
                "https://issuer.example",
                "owner-1",
                "repo-1",
                source_ref,
                "https://example.test/release.yml",
            );

            assert!(matches!(
                decide_signer(&SignerPinState::Unpinned, &identity, &version),
                Err(SignerRejection::StableSourceRef { .. })
            ));
        }
    }

    #[test]
    fn signer_decision_pins_two_workflows_for_two_channels_of_one_source() {
        let prerelease = verified_signer(
            "https://example.test/ci.yml@refs/heads/main",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/heads/main",
            "https://example.test/ci.yml",
        );
        let prerelease_version = ListedVersion::parse("0.0.0-main.1").unwrap();
        let first =
            decide_signer(&SignerPinState::Unpinned, &prerelease, &prerelease_version).unwrap();
        let stable = verified_signer(
            "https://example.test/release.yml@refs/tags/v1.0.0",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/tags/v1.0.0",
            "https://example.test/release.yml",
        );

        let second = decide_signer(
            &first.next,
            &stable,
            &ListedVersion::parse("1.0.0").unwrap(),
        )
        .unwrap();

        assert_eq!(
            second.transition,
            SignerTransition::ChannelPinned(ReleaseChannel::Stable)
        );
        assert!(matches!(
            second.next,
            SignerPinState::Current(CurrentSignerPins {
                workflows: WorkflowPins::Both { .. },
                ..
            })
        ));
    }

    #[test]
    fn signer_decision_checks_source_before_pinning_an_unseen_channel() {
        let current = SignerPinState::Current(CurrentSignerPins {
            source: SourcePin {
                oidc_issuer: "https://issuer.example".into(),
                repository_owner_id: "owner-1".into(),
                repository_id: "repo-1".into(),
            },
            workflows: WorkflowPins::Prerelease(WorkflowPin("https://example.test/ci.yml".into())),
        });
        let other_repo = verified_signer(
            "https://example.test/release.yml@refs/tags/v1.0.0",
            "https://issuer.example",
            "owner-1",
            "repo-2",
            "refs/tags/v1.0.0",
            "https://example.test/release.yml",
        );

        assert!(matches!(
            decide_signer(
                &current,
                &other_repo,
                &ListedVersion::parse("1.0.0").unwrap()
            ),
            Err(SignerRejection::SourceMismatch { .. })
        ));
    }

    #[test]
    fn captured_stable_certificate_is_accepted_from_exact_v_tag() {
        let identity = captured_identity(CAPTURED_AWS_STABLE_BUNDLE);
        let accepted = decide_signer(
            &SignerPinState::Unpinned,
            &identity,
            &ListedVersion::parse(CAPTURED_AWS_STABLE_VERSION).unwrap(),
        )
        .unwrap();
        let SignerPinState::Current(pins) = accepted.next else {
            panic!("first stable contact must establish current signer pins");
        };

        assert_eq!(accepted.transition, SignerTransition::FirstContact);
        assert!(matches!(
            pins.workflows,
            WorkflowPins::Stable(WorkflowPin(ref workflow))
                if workflow.ends_with("/.github/workflows/release.yml")
        ));
        assert_eq!(
            pins.source.oidc_issuer,
            "https://token.actions.githubusercontent.com"
        );
    }

    #[test]
    fn captured_stable_certificate_cannot_be_relabelled_as_another_stable_version() {
        let identity = captured_identity(CAPTURED_AWS_STABLE_BUNDLE);
        let error = decide_signer(
            &SignerPinState::Unpinned,
            &identity,
            &ListedVersion::parse("0.7.1").unwrap(),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            SignerRejection::StableSourceRef { expected, actual }
                if expected == "refs/tags/v0.7.1" && actual == "refs/tags/v0.7.0"
        ));
    }

    #[test]
    fn captured_prerelease_certificate_cannot_be_served_as_a_stable_version() {
        let identity = captured_identity(CAPTURED_AWS_PRERELEASE_BUNDLE);
        let error = decide_signer(
            &SignerPinState::Unpinned,
            &identity,
            &ListedVersion::parse(CAPTURED_AWS_STABLE_VERSION).unwrap(),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            SignerRejection::StableSourceRef { expected, actual }
                if expected == "refs/tags/v0.7.0" && actual == "refs/heads/main"
        ));
    }

    #[test]
    fn captured_prerelease_and_stable_certificates_pin_distinct_workflows_for_one_source() {
        let prerelease = captured_identity(CAPTURED_AWS_PRERELEASE_BUNDLE);
        let stable = captured_identity(CAPTURED_AWS_STABLE_BUNDLE);
        let first = decide_signer(
            &SignerPinState::Unpinned,
            &prerelease,
            &ListedVersion::parse(CAPTURED_AWS_PRERELEASE_VERSION).unwrap(),
        )
        .unwrap();
        let second = decide_signer(
            &first.next,
            &stable,
            &ListedVersion::parse(CAPTURED_AWS_STABLE_VERSION).unwrap(),
        )
        .unwrap();
        let SignerPinState::Current(pins) = second.next else {
            panic!("both signed channels must retain current signer pins");
        };

        let WorkflowPins::Both { stable, prerelease } = pins.workflows else {
            panic!("stable and prerelease must have independent workflow pins");
        };
        assert!(stable.0.ends_with("/.github/workflows/release.yml"));
        assert!(prerelease.0.ends_with("/.github/workflows/ci.yml"));
    }

    #[test]
    fn captured_stable_from_another_repo_fails_the_shared_source_gate() {
        let prerelease = captured_identity(CAPTURED_AWS_PRERELEASE_BUNDLE);
        let other_repo = captured_identity(CAPTURED_AWSCC_STABLE_BUNDLE);
        let first = decide_signer(
            &SignerPinState::Unpinned,
            &prerelease,
            &ListedVersion::parse(CAPTURED_AWS_PRERELEASE_VERSION).unwrap(),
        )
        .unwrap();

        let error = decide_signer(
            &first.next,
            &other_repo,
            &ListedVersion::parse(CAPTURED_AWS_STABLE_VERSION).unwrap(),
        )
        .unwrap_err();

        assert!(matches!(error, SignerRejection::SourceMismatch { .. }));
        assert!(matches!(
            first.next,
            SignerPinState::Current(CurrentSignerPins {
                workflows: WorkflowPins::Prerelease(_),
                ..
            })
        ));
    }

    #[test]
    fn captured_certificates_bind_branch_tag_and_sha_revisions() {
        let listing: RegistryVersions =
            serde_json::from_slice(&captured_listing(CAPTURED_AWS_LISTING)).unwrap();
        let prerelease = captured_identity(CAPTURED_AWS_PRERELEASE_BUNDLE);
        let stable = captured_identity(CAPTURED_AWS_STABLE_BUNDLE);

        bind_registry_revision(
            "main",
            &ListedVersion::parse(CAPTURED_AWS_PRERELEASE_VERSION).unwrap(),
            &listing,
            Some(&prerelease),
        )
        .unwrap();
        bind_registry_revision(
            "12EC945",
            &ListedVersion::parse(CAPTURED_AWS_PRERELEASE_VERSION).unwrap(),
            &listing,
            Some(&prerelease),
        )
        .unwrap();
        bind_registry_revision(
            "v0.7.0",
            &ListedVersion::parse(CAPTURED_AWS_STABLE_VERSION).unwrap(),
            &listing,
            Some(&stable),
        )
        .unwrap();
    }

    #[test]
    fn captured_certificate_rejects_wrong_revision_ref() {
        let listing: RegistryVersions =
            serde_json::from_slice(&captured_listing(CAPTURED_AWS_LISTING)).unwrap();
        let prerelease = captured_identity(CAPTURED_AWS_PRERELEASE_BUNDLE);

        let error = bind_registry_revision(
            "other",
            &ListedVersion::parse(CAPTURED_AWS_PRERELEASE_VERSION).unwrap(),
            &listing,
            Some(&prerelease),
        )
        .unwrap_err();

        assert!(error.contains("does not bind registry revision"), "{error}");
    }

    #[test]
    fn registry_revision_response_without_version_is_rejected_before_download() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let endpoint =
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/revisions/main/download";
        let download: serde_json::Value =
            serde_json::from_slice(CAPTURED_AWS_PRERELEASE_DOWNLOAD).unwrap();
        let artifact_url = download["download_url"].as_str().unwrap();
        let http = captured_registry_base(captured_listing(CAPTURED_AWS_LISTING))
            .json(endpoint, CAPTURED_AWS_PRERELEASE_DOWNLOAD);
        let source = registry_source("carina-rs/aws");
        let mut lock = LockFile::default();

        let error = resolve_registry_revision_with_http(
            &user_dirs,
            dir.path(),
            &source,
            "main",
            "aws",
            &mut lock,
            LockMode::Normal,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("missing field `version`"), "{error}");
        assert!(!http.requested_urls().iter().any(|url| url == artifact_url));
    }

    #[test]
    fn revision_binding_checks_signed_branch_tag_and_sha_against_certificate() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.0.0-main.630.1.g12ec945", false),
                listed_version("0.7.0", false),
            ],
        };
        let branch = verified_signer(
            "https://example.test/ci.yml@refs/heads/main",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/heads/main",
            "https://example.test/ci.yml",
        );
        let branch_version = ListedVersion::parse("0.0.0-main.630.1.g12ec945").unwrap();
        bind_registry_revision("main", &branch_version, &listing, Some(&branch)).unwrap();
        bind_registry_revision("12EC945", &branch_version, &listing, Some(&branch)).unwrap();

        let tag = verified_signer(
            "https://example.test/release.yml@refs/tags/v0.7.0",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/tags/v0.7.0",
            "https://example.test/release.yml",
        );
        bind_registry_revision(
            "v0.7.0",
            &ListedVersion::parse("0.7.0").unwrap(),
            &listing,
            Some(&tag),
        )
        .unwrap();

        assert!(bind_registry_revision("other", &branch_version, &listing, Some(&branch)).is_err());
        assert!(
            bind_registry_revision("abcdef0", &branch_version, &listing, Some(&branch)).is_err()
        );
        assert!(
            bind_registry_revision(
                "v0.7.1",
                &ListedVersion::parse("0.7.0").unwrap(),
                &listing,
                Some(&tag)
            )
            .is_err()
        );
        assert!(
            bind_registry_revision(
                "main",
                &ListedVersion::parse("0.0.0-other.1").unwrap(),
                &listing,
                Some(&branch)
            )
            .is_err()
        );
    }

    #[test]
    fn signed_dotted_branch_binding_requires_matching_ref() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![listed_version("0.0.0-release.1.7.gabc", false)],
        };
        let identity = verified_signer(
            "https://example.test/ci.yml@refs/heads/release.1",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/heads/release.1",
            "https://example.test/ci.yml",
        );
        let version = ListedVersion::parse("0.0.0-release.1.7.gabc").unwrap();

        bind_registry_revision("release.1", &version, &listing, Some(&identity)).unwrap();
        assert!(bind_registry_revision("release", &version, &listing, Some(&identity)).is_err());
    }

    #[test]
    fn signed_branch_binding_requires_a_numeric_build_identifier() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![listed_version("0.0.0-main.gabc1234", false)],
        };
        let identity = verified_signer(
            "https://example.test/ci.yml@refs/heads/main",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/heads/main",
            "https://example.test/ci.yml",
        );

        assert!(
            bind_registry_revision(
                "main",
                &ListedVersion::parse("0.0.0-main.gabc1234").unwrap(),
                &listing,
                Some(&identity),
            )
            .is_err()
        );
    }

    #[test]
    fn unsigned_branch_binding_requires_numeric_after_the_exact_branch() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.0.0-feature.2.gaaa", false),
                listed_version("0.0.0-feature.x.3.gbbb", false),
            ],
        };
        let feature_x = Version::parse("0.0.0-feature.x.3.gbbb").unwrap();

        assert!(!branch_build_matches(&feature_x, "feature"));
        assert!(branch_build_matches(&feature_x, "feature.x"));

        bind_registry_revision(
            "feature",
            &ListedVersion::parse("0.0.0-feature.2.gaaa").unwrap(),
            &listing,
            None,
        )
        .unwrap();
        bind_registry_revision(
            "feature.x",
            &ListedVersion::parse("0.0.0-feature.x.3.gbbb").unwrap(),
            &listing,
            None,
        )
        .unwrap();
    }

    #[test]
    fn unsigned_dotted_numeric_branch_requires_the_highest_listed_build() {
        // §4 gives unsigned builds the signed prefix-plus-numeric rule; registry grouping differs for numeric branch segments.
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.0.0-release-1.2.5.gaaa", false),
                listed_version("0.0.0-release-1.2.9.gbbb", false),
            ],
        };

        assert!(
            bind_registry_revision(
                "release-1.2",
                &ListedVersion::parse("0.0.0-release-1.2.5.gaaa").unwrap(),
                &listing,
                None,
            )
            .is_err()
        );
        bind_registry_revision(
            "release-1.2",
            &ListedVersion::parse("0.0.0-release-1.2.9.gbbb").unwrap(),
            &listing,
            None,
        )
        .unwrap();
    }

    #[test]
    fn unsigned_branch_binding_ignores_versions_without_a_numeric_identifier() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.0.0-main.2.gaaa", false),
                listed_version("0.0.0-main.gabc", false),
            ],
        };

        bind_registry_revision(
            "main",
            &ListedVersion::parse("0.0.0-main.2.gaaa").unwrap(),
            &listing,
            None,
        )
        .unwrap();
    }

    #[test]
    fn branch_build_matching_requires_exact_branch_then_numeric_and_selects_highest() {
        let main_2 = Version::parse("0.0.0-main.2.gaaaaaaa").unwrap();
        let main_10 = Version::parse("0.0.0-main.10.gbbbbbbb").unwrap();

        assert!(branch_build_matches(&main_2, "main"));
        assert!(branch_build_matches(&main_10, "main"));
        assert!(!branch_build_matches(
            &Version::parse("0.0.0-2.gccccccc").unwrap(),
            "2"
        ));
        assert!(!branch_build_matches(
            &Version::parse("1.0.0-alpha.1").unwrap(),
            "alpha"
        ));
        assert!(!branch_build_matches(
            &Version::parse("0.0.0-main.gabc").unwrap(),
            "main"
        ));

        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.0.0-main.2.gaaaaaaa", false),
                listed_version("0.0.0-main.10.gbbbbbbb", false),
                listed_version("0.0.0-2.gccccccc", false),
                listed_version("1.0.0-alpha.1", false),
            ],
        };
        bind_registry_revision(
            "main",
            &ListedVersion::parse("0.0.0-main.10.gbbbbbbb").unwrap(),
            &listing,
            None,
        )
        .unwrap();
        assert!(
            bind_registry_revision(
                "main",
                &ListedVersion::parse("0.0.0-main.2.gaaaaaaa").unwrap(),
                &listing,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn locked_unsigned_revision_uses_dotted_branch_without_reselecting() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.0.0-feature.x.3.gaaa", false),
                listed_version("0.0.0-feature.x.10.gbbb", false),
            ],
        };
        let locked = ListedVersion::parse("0.0.0-feature.x.3.gaaa").unwrap();

        bind_registry_revision_with_selection(
            "feature.x",
            &locked,
            &listing,
            None,
            RegistryRevisionSelection::Locked,
        )
        .unwrap();
        assert!(
            bind_registry_revision_with_selection(
                "feature.x",
                &locked,
                &listing,
                None,
                RegistryRevisionSelection::Resolved,
            )
            .is_err()
        );
    }

    #[test]
    fn revision_binding_does_not_fall_back_from_a_listed_yanked_stable_tag() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.7.0", true),
                listed_version("0.0.0-main.1", false),
            ],
        };
        let identity = verified_signer(
            "https://example.test/ci.yml@refs/tags/v0.7.0",
            "https://issuer.example",
            "owner-1",
            "repo-1",
            "refs/tags/v0.7.0",
            "https://example.test/ci.yml",
        );

        assert!(
            bind_registry_revision(
                "v0.7.0",
                &ListedVersion::parse("0.0.0-main.1").unwrap(),
                &listing,
                Some(&identity),
            )
            .is_err()
        );
    }

    #[test]
    fn unsigned_revision_binding_requires_highest_branch_and_refuses_sha() {
        let listing = RegistryVersions {
            sequence: None,
            valid_until: None,
            versions: vec![
                listed_version("0.0.0-main.1", false),
                listed_version("0.0.0-main.2", false),
                listed_version("0.7.0", false),
            ],
        };

        bind_registry_revision(
            "main",
            &ListedVersion::parse("0.0.0-main.2").unwrap(),
            &listing,
            None,
        )
        .unwrap();
        assert!(
            bind_registry_revision(
                "main",
                &ListedVersion::parse("0.0.0-main.1").unwrap(),
                &listing,
                None
            )
            .is_err()
        );
        bind_registry_revision(
            "v0.7.0",
            &ListedVersion::parse("0.7.0").unwrap(),
            &listing,
            None,
        )
        .unwrap();
        assert!(
            bind_registry_revision(
                "v0.7.0",
                &ListedVersion::parse("0.0.0-main.2").unwrap(),
                &listing,
                None,
            )
            .is_err()
        );
        assert!(
            bind_registry_revision(
                "12ec945",
                &ListedVersion::parse("0.0.0-main.2").unwrap(),
                &listing,
                None
            )
            .is_err()
        );
    }

    fn discovery_pin(api_base_url: &str) -> RegistryDiscoveryPin {
        RegistryDiscoveryPin {
            api_base_url: api_base_url.into(),
            additional: UnconsumedDiscoveryValues::default(),
        }
    }

    fn discovery_pin_with_unconsumed_values<const N: usize>(
        api_base_url: &str,
        values: [(&str, &str); N],
    ) -> RegistryDiscoveryPin {
        RegistryDiscoveryPin {
            api_base_url: api_base_url.into(),
            additional: UnconsumedDiscoveryValues::try_from_values(
                values
                    .into_iter()
                    .map(|(field, value)| (field.into(), value.into()))
                    .collect(),
            )
            .unwrap(),
        }
    }

    fn registry_host_lock(api_base_url: &str) -> RegistryHostLock {
        RegistryHostLock::pinned(discovery_pin(api_base_url))
    }

    fn registry_host_table(
        hostname: &str,
        api_base_url: &str,
    ) -> BTreeMap<CanonicalRegistryHostname, RegistryHostLock> {
        BTreeMap::from([(hostname.into(), registry_host_lock(api_base_url))])
    }

    fn resolved_registry(hostname: &str, api_base_url: &str) -> ResolvedRegistry {
        ResolvedRegistry {
            hostname: hostname.into(),
            discovery_pin: discovery_pin(api_base_url),
        }
    }

    fn fully_protected_lock_toml() -> String {
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source("carina-rs/aws"),
                    version: "0.5.0".into(),
                    constraint: None,
                },
                sha256: "abc".into(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: signed_fixture_pin(),
                    transparency_log_present: true,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        lock.to_toml_string().unwrap()
    }

    fn reset_pending_lock_toml() -> String {
        let mut lock = lock_with_registry_security_state(signed_fixture_pin());
        lock.prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        lock.to_toml_string().unwrap()
    }

    fn pending_discovery_lock_toml() -> &'static str {
        r#"version = 6

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = false

[[registry_host."registry.carina-rs.dev".migration_pending_discovery_pins]]
api_base_url = "https://registry.carina-rs.dev/v1/providers/"
discovery_sha256 = "legacy-discovery-sha256"

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "version"
version = "0.5.0"
constraint = "^0.5"
sha256 = "pinned-provider-sha256"

[provider.registry]
resolved_hostname = "registry.carina-rs.dev"
sequence_present = true
sequence = 7
sequence_anchor_established = true
sequence_anchor = 5
valid_until_present = true
yanked_versions = ["0.3.0", "0.4.0"]
signature_state = "required_current"
source_oidc_issuer = "issuer-a"
source_repository_owner_id = "owner"
source_repository_id = "identity-a"
stable_workflow = "release.yml"
transparency_log_present = true
"#
    }

    fn pending_discovery_pins_in(serialized: &str, hostname: &str) -> Vec<toml::Value> {
        let lock: toml::Value = toml::from_str(serialized).unwrap();
        lock.get("registry_host")
            .and_then(|hosts| hosts.get(hostname))
            .and_then(|host| host.get("migration_pending_discovery_pins"))
            .and_then(toml::Value::as_array)
            .expect("migrated hosts must serialize a pending-pin array")
            .clone()
    }

    fn lock_with_registry_security_state(signature: RegistrySignatureProtection) -> LockFile {
        lock_with_registry_security_state_for_host("registry.carina-rs.dev", signature)
    }

    fn lock_with_registry_security_state_for_host(
        hostname: &str,
        signature: RegistrySignatureProtection,
    ) -> LockFile {
        let api_base_url = format!("https://{hostname}/v1/providers/");
        LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: registry_host_table(hostname, &api_base_url),
            provider: vec![LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source("carina-rs/aws"),
                    version: "0.5.0".into(),
                    constraint: Some("^0.5".into()),
                },
                sha256: "pinned-shasum".into(),
                registry: Some(RegistryLock {
                    resolved_hostname: hostname.into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(5),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions(BTreeSet::from(["0.4.0".into()])),
                    signature,
                    transparency_log_present: true,
                }),
            }],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        }
    }

    fn lock_with_duplicate_registry_source(signature: RegistrySignatureProtection) -> LockFile {
        let mut lock = lock_with_registry_security_state(signature);
        let protected = lock.provider.pop().unwrap();
        lock.provider = vec![
            version_entry::<RegistryLock>("carina-rs/aws", "0.4.0"),
            protected,
        ];
        lock
    }

    fn assert_known_yank_is_still_refused(lock: &LockFile) {
        let source = registry_source("carina-rs/aws");
        let known = lock.known_registry_ratchets("carina-rs/aws").unwrap();
        assert!(
            known.yanked_versions.contains("0.4.0"),
            "the consumer-facing ratchets must retain the recorded yank"
        );
        let listing = RegistryVersions {
            sequence: Some(7),
            valid_until: Some("2999-01-01T00:00:00Z".into()),
            versions: vec![RegistryVersion {
                version: "0.4.0".into(),
                yanked: false,
            }],
        };
        let error = match ValidatedRegistryListing::validate(
            &source,
            &listing,
            &known,
            lock.registry_sequence_previous_state("carina-rs/aws"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        ) {
            Ok(_) => panic!("an explicitly recorded yank must not be reversible"),
            Err(error) => error,
        };
        assert!(error.contains("yanked flag disappeared"), "{error}");
        assert!(error.contains("0.4.0"), "{error}");
    }

    fn lock_toml_error(content: &str) -> LockFileError {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        fs::write(&lock_path, content).unwrap();
        load_lock_file_for_test(&lock_path)
            .expect_err("invalid protection metadata must be rejected")
    }

    fn assert_lock_toml_is_rejected(content: &str) {
        let error = lock_toml_error(content);
        assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
    }

    fn version_entry<R>(source: &str, version: &str) -> LockEntry<R> {
        LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::Version {
                source: registry_source(source),
                version: version.into(),
                constraint: None,
            },
            sha256: "abc".into(),
            registry: None,
        }
    }

    fn github_release_entry<R>(source: &str, version: &str) -> LockEntry<R> {
        LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: "abc".into(),
            registry: None,
        }
    }

    fn revision_entry<R>(source: &str, revision: &str, sha: &str) -> LockEntry<R> {
        LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::Revision {
                source: github_source(source),
                revision: revision.into(),
                resolved_sha: commit_sha(sha),
                artifact_id: artifact_id(42),
            },
            sha256: "abc".into(),
            registry: None,
        }
    }

    #[test]
    fn revision_lock_round_trip_preserves_artifact_id() {
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(
            "github.com/carina-rs/carina-provider-awscc",
            "main",
            TEST_COMMIT_SHA,
        ));

        let serialized = lock.to_toml_string().unwrap();
        assert!(serialized.contains("artifact_id = 42"), "{serialized}");

        let parsed =
            LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(
            parsed.provider[0].kind,
            LockEntryKind::Revision {
                source: github_source("github.com/carina-rs/carina-provider-awscc"),
                revision: "main".into(),
                resolved_sha: commit_sha(TEST_COMMIT_SHA),
                artifact_id: artifact_id(42),
            }
        );
    }

    #[test]
    fn malformed_revision_artifact_id_is_a_parse_error() {
        let serialized = format!(
            r#"version = {}

[[provider]]
name = "awscc"
source = "github.com/carina-rs/carina-provider-awscc"
mode = "revision"
revision = "main"
resolved_sha = "{TEST_COMMIT_SHA}"
artifact_id = "not-a-number"
sha256 = "malformed"
"#,
            LockFile::CURRENT_VERSION
        );

        let error = LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock"))
            .expect_err("a present but malformed artifact ID must not be dropped");

        assert!(matches!(&error, LockFileError::Parse { .. }), "{error}");
        let rendered = error.to_string();
        assert!(rendered.contains("expected u64"), "{rendered}");
    }

    #[test]
    fn revision_entry_with_misspelled_artifact_id_is_rejected() {
        let serialized = format!(
            r#"version = {}

[[provider]]
name = "awscc"
source = "github.com/carina-rs/carina-provider-awscc"
mode = "revision"
revision = "main"
resolved_sha = "{TEST_COMMIT_SHA}"
artifact_ld = 42
sha256 = "malformed"
"#,
            LockFile::CURRENT_VERSION
        );

        let error = LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock"))
            .expect_err("a misspelled artifact ID must reach typed deserialization");

        assert!(matches!(&error, LockFileError::Parse { .. }), "{error}");
        let rendered = error.to_string();
        assert!(rendered.contains("artifact_id"), "{rendered}");
    }

    #[test]
    fn malformed_current_revision_shas_fail_lock_parsing_without_panicking() {
        let invalid_values = [
            "../..".to_string(),
            "日本語".to_string(),
            TEST_COMMIT_SHA.to_ascii_uppercase(),
            format!("{TEST_COMMIT_SHA}&event=x"),
        ];

        for invalid in invalid_values {
            let serialized = format!(
                r#"version = {}

[[provider]]
name = "awscc"
source = "github.com/carina-rs/carina-provider-awscc"
mode = "revision"
revision = "main"
resolved_sha = {invalid:?}
artifact_id = 42
sha256 = "malformed"
"#,
                LockFile::CURRENT_VERSION
            );

            let result = std::panic::catch_unwind(|| {
                LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock"))
            });
            let error = result
                .expect("malformed resolved SHA must not panic")
                .expect_err("malformed resolved SHA must fail lock parsing");
            assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
        }
    }

    fn provider_config(source: &str, revision: Option<&str>) -> ProviderConfig {
        ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "awscc".into(),
            source: Some(source.parse().unwrap()),
            version: None,
            revision: revision.map(|r| r.into()),
            attributes: Default::default(),
            default_tags: Default::default(),
            unresolved_attributes: Default::default(),
            binding: None,
        }
    }

    fn local_file_source(path: &Path) -> FileSource {
        match format!("file://{}", path.display())
            .parse::<ProviderSource>()
            .unwrap()
        {
            ProviderSource::File(source) => source,
            ProviderSource::Remote(_) => panic!("expected file source"),
        }
    }

    #[test]
    fn registry_version_models_optional_yanked_flag() {
        let listing: RegistryVersions = serde_json::from_str(
            r#"{"versions":[{"version":"1.2.3","protocols":["1"]},{"version":"1.1.0","protocols":["1"],"yanked":false},{"version":"1.0.0","protocols":["1"],"yanked":true}]}"#,
        )
        .unwrap();

        assert!(!listing.versions[0].yanked);
        assert!(!listing.versions[1].yanked);
        assert!(listing.versions[2].yanked);
    }

    fn listed_version(version: &str, yanked: bool) -> RegistryVersion {
        RegistryVersion {
            version: version.into(),
            yanked,
        }
    }

    fn select_from_listing(
        versions: &[RegistryVersion],
        config: &ProviderLoadingConfig,
    ) -> Result<String, String> {
        let candidates = SelectableRegistryVersions::from_listing(versions);
        select_registry_version(&candidates, config.name(), config.version())
    }

    #[test]
    fn registry_constraint_selection_skips_yanked_versions() {
        let config = versioned_config("carina-rs/aws", ">=1.0.0");
        let versions = [
            listed_version("1.0.0", false),
            listed_version("2.0.0", true),
        ];

        assert_eq!(
            select_from_listing(&versions, &config.loading_projection()).unwrap(),
            "1.0.0"
        );
    }

    #[test]
    fn registry_unconstrained_selection_skips_yanked_versions() {
        let config = provider_config("carina-rs/aws", None);
        let versions = [
            listed_version("1.0.0", false),
            listed_version("2.0.0", true),
        ];

        assert_eq!(
            select_from_listing(&versions, &config.loading_projection()).unwrap(),
            "1.0.0"
        );
    }

    #[test]
    fn registry_constraint_error_names_skipped_yanked_versions() {
        let config = versioned_config("carina-rs/aws", ">=1.0.0, <2.0.0");
        let versions = [
            listed_version("0.9.0", false),
            listed_version("1.1.0", true),
            listed_version("1.5.0", true),
            listed_version("2.0.0", true),
        ];

        let error = select_from_listing(&versions, &config.loading_projection()).unwrap_err();

        assert!(error.contains("yanked"), "{error}");
        assert!(error.contains("1.1.0"), "{error}");
        assert!(error.contains("1.5.0"), "{error}");
        let skipped = error.split_once("skipped: ").unwrap().1;
        assert!(!skipped.contains("2.0.0"), "{error}");
    }

    #[test]
    fn registry_unconstrained_error_names_skipped_yanked_versions() {
        let config = provider_config("carina-rs/aws", None);
        let versions = [listed_version("1.0.0", true), listed_version("2.0.0", true)];

        let error = select_from_listing(&versions, &config.loading_projection()).unwrap_err();

        assert!(error.contains("yanked"), "{error}");
        assert!(error.contains("1.0.0"), "{error}");
        assert!(error.contains("2.0.0"), "{error}");
    }

    #[test]
    fn cache_path_wasm_preserves_github_and_registry_layouts() {
        let base = Path::new("/tmp/project");
        for (source, expected) in [
            (
                "github.com/carina-rs/carina-provider-awscc",
                "/tmp/project/.carina/providers/github.com/carina-rs/carina-provider-awscc/0.1.0/carina-provider-awscc.wasm",
            ),
            (
                "carina-rs/awscc",
                "/tmp/project/.carina/providers/carina-rs/awscc/0.1.0/awscc.wasm",
            ),
            (
                "registry.example.com/carina-rs/awscc",
                "/tmp/project/.carina/providers/registry.example.com/carina-rs/awscc/0.1.0/awscc.wasm",
            ),
        ] {
            assert_eq!(
                cache_path_wasm(
                    &carina_core::paths::ResolvedPath::new(base).unwrap(),
                    &source_key(source),
                    "0.1.0"
                )
                .as_path(),
                PathBuf::from(expected)
            );
        }
    }

    /// Issue #2032: a lock-backed project-cache hit must remain represented in
    /// the in-memory lock so a subsequent save cannot silently wipe the pin.
    #[test]
    fn resolve_upserts_lock_entry_when_wasm_cache_is_hit() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let base = dir.path();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";

        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::File::create(&wasm_path)
            .unwrap()
            .write_all(b"fake wasm content")
            .unwrap();

        let cached_sha256 =
            sha256_file(&carina_core::paths::ResolvedPath::new(&wasm_path).unwrap()).unwrap();
        let mut lock_file = LockFile::default();
        let mut lock_entry = github_release_entry(source, version);
        lock_entry.sha256 = cached_sha256.clone();
        lock_file.upsert(lock_entry);
        record_test_github_origin_download(&user_dirs, &source_key(source), &cached_sha256, None)
            .unwrap();
        resolve_provider_with_http(
            &user_dirs,
            base,
            &provider_source(source),
            version,
            "awscc",
            &mut lock_file,
            &FakeRegistryHttp::default(),
        )
        .unwrap();

        let entry = lock_file
            .find_by_source(source)
            .expect("cache-hit path must upsert a lock entry");
        match &entry.kind {
            LockEntryKind::GithubRelease {
                source: _,
                version: locked,
                tag: _,
                asset_id: _,
                constraint: _,
            } => assert_eq!(locked.to_string(), version),
            other => panic!("expected GithubRelease variant, got {other:?}"),
        }
        assert_eq!(entry.sha256, cached_sha256);
    }

    /// Round-trip a version-mode entry through TOML. The serialized form carries
    /// an explicit `mode = "version"` discriminator.
    #[test]
    fn version_mode_toml_roundtrip() {
        let source = "carina-rs/aws";
        let lock = LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: BTreeMap::new(),
            provider: vec![LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source(source),
                    version: "0.5.2".into(),
                    constraint: Some("~0.5.0".into()),
                },
                sha256: "abc123".into(),
                registry: None,
            }],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        };
        let toml_str = lock.to_toml_string().unwrap();
        assert_eq!(
            toml_str,
            r#"version = 6

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "version"
version = "0.5.2"
constraint = "~0.5.0"
sha256 = "abc123"
"#
        );
        assert!(
            toml_str.contains("mode = \"version\""),
            "serialized form should tag the variant: {toml_str}"
        );

        let loaded =
            LockFile::from_toml_str(&toml_str, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(loaded.provider[0].kind, lock.provider[0].kind);
        assert_eq!(loaded.to_toml_string().unwrap(), toml_str);
    }

    #[test]
    fn github_release_mode_toml_roundtrip_records_exact_tag() {
        let source = "github.com/carina-rs/carina-provider-aws";
        let lock = LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: BTreeMap::new(),
            provider: vec![LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::GithubRelease {
                    source: github_source(source),
                    version: Version::parse("0.5.2").unwrap(),
                    tag: crate::github_location::ReleaseTag::from_lock("v0.5.2".into()),
                    asset_id: release_asset_id(42),
                    constraint: Some("~0.5.0".into()),
                },
                sha256: "abc123".into(),
                registry: None,
            }],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        };

        let toml_str = lock.to_toml_string().unwrap();
        assert_eq!(
            toml_str,
            r#"version = 6

[[provider]]
name = "aws"
source = "github.com/carina-rs/carina-provider-aws"
mode = "release"
version = "0.5.2"
tag = "v0.5.2"
asset_id = 42
constraint = "~0.5.0"
sha256 = "abc123"
"#
        );

        assert!(toml_str.contains("mode = \"release\""), "{toml_str}");
        assert!(toml_str.contains("tag = \"v0.5.2\""), "{toml_str}");
        assert!(toml_str.contains("asset_id = 42"), "{toml_str}");
        let loaded =
            LockFile::from_toml_str(&toml_str, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(loaded.provider[0].kind, lock.provider[0].kind);
        assert_eq!(loaded.to_toml_string().unwrap(), toml_str);
    }

    #[test]
    fn github_release_entry_without_asset_id_is_rejected() {
        let error = LockFile::from_toml_str(
            r#"version = 6

[[provider]]
name = "widget"
source = "github.com/acme/widget"
mode = "release"
version = "0.1.0"
tag = "v0.1.0"
sha256 = "abc"
"#,
            Path::new("carina-providers.lock"),
        )
        .unwrap_err();

        assert!(matches!(&error, LockFileError::Parse { .. }));
        assert!(error.to_string().contains("asset_id"), "{error}");
    }

    /// Registry-revision mode records both the originating branch and resolved
    /// published version under its own lock variant.
    #[test]
    fn registry_revision_mode_toml_roundtrip() {
        let lock = LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: BTreeMap::new(),
            provider: vec![LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::RegistryRevision {
                    source: registry_source("carina-rs/aws"),
                    revision: "main".into(),
                    version: "0.0.0-main.10.bbb".into(),
                },
                sha256: "abc123".into(),
                registry: None,
            }],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        };
        let toml_str = lock.to_toml_string().unwrap();
        assert_eq!(
            toml_str,
            r#"version = 6

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "registryrevision"
revision = "main"
version = "0.0.0-main.10.bbb"
sha256 = "abc123"
"#
        );
        assert!(
            toml_str.contains("mode = \"registryrevision\""),
            "serialized form should tag the variant: {toml_str}"
        );
        assert!(toml_str.contains("revision = \"main\""), "{toml_str}");
        assert!(
            toml_str.contains("version = \"0.0.0-main.10.bbb\""),
            "{toml_str}"
        );

        let loaded =
            LockFile::from_toml_str(&toml_str, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(loaded.provider[0].kind, lock.provider[0].kind);
        assert_eq!(loaded.to_toml_string().unwrap(), toml_str);
    }

    /// Revision-mode round-trip with the new tag. Note no `version` field.
    #[test]
    fn revision_mode_toml_roundtrip() {
        let lock = LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: BTreeMap::new(),
            provider: vec![revision_entry(
                "github.com/carina-rs/carina-provider-awscc",
                "main",
                "81b6910fb34e84784daac2a02c915e821b2da570",
            )],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        };
        let toml_str = lock.to_toml_string().unwrap();
        assert_eq!(
            toml_str,
            r#"version = 6

[[provider]]
name = "awscc"
source = "github.com/carina-rs/carina-provider-awscc"
mode = "revision"
revision = "main"
resolved_sha = "81b6910fb34e84784daac2a02c915e821b2da570"
artifact_id = 42
sha256 = "abc"
"#
        );
        assert!(
            toml_str.contains("mode = \"revision\""),
            "serialized form should tag the variant: {toml_str}"
        );
        assert!(
            !toml_str.contains("version = \""),
            "revision-mode entry must not serialize a version field: {toml_str}"
        );

        let loaded =
            LockFile::from_toml_str(&toml_str, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(loaded.provider[0].kind, lock.provider[0].kind);
        assert_eq!(loaded.to_toml_string().unwrap(), toml_str);
    }

    #[test]
    fn file_mode_toml_roundtrip() {
        let lock = LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: BTreeMap::new(),
            provider: vec![LockEntry {
                name: "test".into(),
                kind: LockEntryKind::File {
                    source: test_file_source("file:///tmp/my-provider.wasm"),
                },
                sha256: "abc".into(),
                registry: None,
            }],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        };
        let toml_str = lock.to_toml_string().unwrap();
        assert_eq!(
            toml_str,
            r#"version = 6

[[provider]]
name = "test"
source = "file:///tmp/my-provider.wasm"
mode = "file"
sha256 = "abc"
"#
        );
        assert!(toml_str.contains("mode = \"file\""), "{toml_str}");

        let loaded =
            LockFile::from_toml_str(&toml_str, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(loaded.provider[0].kind, lock.provider[0].kind);
        assert_eq!(loaded.to_toml_string().unwrap(), toml_str);
    }

    #[test]
    fn egress_lock_record_roundtrips_with_sorted_multiline_hosts() {
        let input = r#"version = 6

[[provider]]
name = "test"
source = "file:///tmp/my-provider.wasm"
mode = "file"
sha256 = "abc"

[provider.egress]
consent = "explicit"
hosts = ["z.example.com", "**.example.com", "a.example.com"]
"#;
        let lock = LockFile::from_toml_str(input, Path::new("carina-providers.lock")).unwrap();

        let serialized = lock.to_toml_string().unwrap();
        assert!(serialized.contains("[provider.egress]"), "{serialized}");
        assert!(
            serialized.contains("consent = \"explicit\""),
            "{serialized}"
        );
        assert!(
            serialized.contains(
                "hosts = [\n    \"**.example.com\",\n    \"a.example.com\",\n    \"z.example.com\",\n]"
            ),
            "{serialized}"
        );

        let reparsed =
            LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(reparsed.egress, lock.egress);
    }

    fn remote_egress_component(hosts: &[&str], marker: &str) -> Vec<u8> {
        let declaration = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "hosts": hosts,
        }))
        .unwrap();
        let mut component = wasm_encoder::Component::new();
        component.section(&wasm_encoder::CustomSection {
            name: Cow::Borrowed("carina:egress"),
            data: Cow::Owned(declaration),
        });
        component.section(&wasm_encoder::CustomSection {
            name: Cow::Borrowed("test:artifact-marker"),
            data: Cow::Owned(marker.as_bytes().to_vec()),
        });
        component.finish()
    }

    fn remote_egress_load(source: &str, hosts: &[&str], marker: &str) -> VerifiedLoad {
        let bytes = remote_egress_component(hosts, marker);
        let identity = ProviderLoadIdentity::new(
            "mock".into(),
            ProviderTrust::untrusted(),
            ProviderLoadSource::Remote {
                source: source_key(source),
            },
        );
        VerifiedLoad::for_test(bytes, identity)
    }

    fn signed_registry_egress_load(hosts: &[&str], marker: &str) -> VerifiedLoad {
        let bytes = remote_egress_component(hosts, marker);
        let source = source_key("carina-rs/aws");
        let sha256 = sha256_bytes(&bytes);
        let user_dirs = carina_core::TestUserDirs::new();
        let signer =
            RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
                source: SourcePin {
                    oidc_issuer: "https://token.actions.githubusercontent.com".into(),
                    repository_owner_id: "260157389".into(),
                    repository_id: "123".into(),
                },
                workflows: WorkflowPins::Prerelease(WorkflowPin(
                    "https://github.com/carina-rs/carina-provider-aws/.github/workflows/ci.yml"
                        .into(),
                )),
            }));
        let verified_signer = verified_signer(
            "https://github.com/carina-rs/carina-provider-aws/.github/workflows/ci.yml@refs/heads/main",
            "https://token.actions.githubusercontent.com",
            "260157389",
            "123",
            "refs/heads/main",
            "https://github.com/carina-rs/carina-provider-aws/.github/workflows/ci.yml",
        );
        record_verified_registry_origin_download(
            &user_dirs,
            &source,
            "https://downloads.example.test/aws.wasm",
            &sha256,
            &signer,
            &verified_signer,
        )
        .unwrap();
        let verified_identity = load_user_verified_identity(&user_dirs, &sha256, &source)
            .unwrap()
            .unwrap();
        let trust = ProviderTrust::from_verified_remote(&verified_identity).unwrap();
        let identity =
            ProviderLoadIdentity::new("aws".into(), trust, ProviderLoadSource::Remote { source });
        VerifiedLoad::for_test(bytes, identity)
    }

    fn current_carina_rs_signature() -> RegistrySignatureProtection {
        RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
            source: SourcePin {
                oidc_issuer: "https://token.actions.githubusercontent.com".into(),
                repository_owner_id: "260157389".into(),
                repository_id: "123".into(),
            },
            workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
        }))
    }

    fn installed_registry_consent_fixture(
        project: &Path,
        user_dirs: &UserDirs,
        source: &str,
        signature: Option<&RegistrySignatureProtection>,
    ) -> (InstalledProvider, LockFile) {
        let bytes = remote_egress_component(&["api.example.com"], "signer-consent");
        let sha256 = sha256_bytes(&bytes);
        let registry_source = registry_source(source);
        let mut lock = lock_with_registry_security_state_for_host(
            registry_source.hostname(),
            signature
                .cloned()
                .unwrap_or(RegistrySignatureProtection::NotRequired),
        );
        lock.provider[0].name = "widget".into();
        lock.provider[0].kind = LockEntryKind::Version {
            source: registry_source,
            version: "0.5.0".into(),
            constraint: None,
        };
        lock.provider[0].sha256 = sha256.clone();
        let project_dir = carina_core::paths::ResolvedPath::new(project).unwrap();
        let wasm_path = cache_path_wasm(&project_dir, &source_key(source), "0.5.0");
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, &bytes).unwrap();
        if let Some(signature) = signature {
            let signer = verified_signer(
                "https://github.com/example/provider/.github/workflows/release.yml@refs/tags/v0.5.0",
                "https://token.actions.githubusercontent.com",
                "260157389",
                "123",
                "refs/tags/v0.5.0",
                "https://github.com/example/provider/.github/workflows/release.yml",
            );
            record_verified_registry_origin_download(
                user_dirs,
                &source_key(source),
                "https://downloads.example.test/widget.wasm",
                &sha256,
                signature,
                &signer,
            )
            .unwrap();
        }
        lock.save(&provider_lock_path(project)).unwrap();
        let mut config = provider_config(source, None);
        config.name = "widget".into();
        let installed =
            find_installed_provider(&project_dir, &config.loading_projection()).unwrap();
        (installed, lock)
    }

    fn load_for_consent_test(installed: &InstalledProvider, user_dirs: &UserDirs) -> VerifiedLoad {
        block_on(installed.load_with(user_dirs, |load| async move {
            Ok::<_, std::convert::Infallible>(load)
        }))
        .unwrap_or_else(|error| panic!("provider must reach the consent path: {error}"))
    }

    fn assert_explicit_consent_for_load(
        installed: &InstalledProvider,
        user_dirs: &UserDirs,
        project: &Path,
        lock: &mut LockFile,
    ) -> String {
        let load = load_for_consent_test(installed, user_dirs);
        assert!(load.carina_rs_signed().is_none());
        let declaration = crate::VerifiedEgressDeclaration::read(&load).unwrap();
        let error = crate::ConsentedEgress::from_lock(None, declaration.clone(), None).unwrap_err();
        assert_eq!(error, crate::EgressConsentError::MissingConsent);
        assert_eq!(
            error.to_string(),
            "the provider declares egress hosts but has no consented egress record"
        );
        let mut output = Vec::new();
        let mut prompts = 0;
        initialize_resolved_egress_with(
            &carina_core::paths::ResolvedPath::new(project).unwrap(),
            ResolvedEgressDeclaration {
                declaration: declaration.clone(),
                signed: load.carina_rs_signed(),
            },
            &lock.clone(),
            lock,
            LockMode::Normal,
            &mut InitializedEgressDeclarations::default(),
            &mut |source| {
                prompts += 1;
                crate::egress::prompt_for_explicit_consent(
                    source,
                    &mut std::io::Cursor::new(b"yes\n"),
                    &mut output,
                )
                .unwrap()
                .ok_or_else(|| ResolveAllError::Other("test refused consent".into()))
            },
        )
        .unwrap();
        assert_eq!(prompts, 1);
        let locked = lock
            .locked_egress(
                &declaration,
                &carina_core::paths::ResolvedPath::new(project).unwrap(),
            )
            .unwrap();
        assert!(locked.explicit_consent().is_some());
        assert!(
            lock.to_toml_string()
                .unwrap()
                .contains("consent = \"explicit\"")
        );
        let consented =
            crate::ConsentedEgress::from_lock(Some(&locked), declaration, None).unwrap();
        assert!(consented.allows("api.example.com"));
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn registry_carina_rs_signer_auto_consents_for_arbitrary_sources() {
        for source in [
            "carina-rs/aws",
            "example/widget",
            "registry.example.com/vendor/database",
        ] {
            let project = tempfile::tempdir().unwrap();
            let user_dirs = carina_core::TestUserDirs::new();
            let (installed, mut lock) = installed_registry_consent_fixture(
                project.path(),
                &user_dirs,
                source,
                Some(&current_carina_rs_signature()),
            );
            let load = load_for_consent_test(&installed, &user_dirs);
            let signed = load
                .carina_rs_signed()
                .expect("Current carina-rs signer must auto-consent");
            let declaration = crate::VerifiedEgressDeclaration::read(&load).unwrap();
            initialize_resolved_egress_with(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                ResolvedEgressDeclaration {
                    declaration,
                    signed: Some(signed),
                },
                &lock.clone(),
                &mut lock,
                LockMode::Normal,
                &mut InitializedEgressDeclarations::default(),
                &mut |_| panic!("signed provider must not prompt for explicit consent"),
            )
            .unwrap();
            assert!(
                lock.to_toml_string()
                    .unwrap()
                    .contains("consent = \"carina-rs-signed\"")
            );
        }
    }

    #[test]
    fn registry_without_current_carina_rs_signer_requires_explicit_consent() {
        let mut other = current_carina_rs_signature();
        let RegistrySignatureProtection::Required(SignerPinState::Current(pins)) = &mut other
        else {
            unreachable!()
        };
        pins.source.repository_owner_id = "999".into();
        for signature in [
            Some(other),
            Some(RegistrySignatureProtection::NotRequired),
            Some(RegistrySignatureProtection::Required(
                SignerPinState::Unpinned,
            )),
            None,
        ] {
            let project = tempfile::tempdir().unwrap();
            let user_dirs = carina_core::TestUserDirs::new();
            let (installed, mut lock) = installed_registry_consent_fixture(
                project.path(),
                &user_dirs,
                "carina-rs/aws",
                signature.as_ref(),
            );
            assert_explicit_consent_for_load(&installed, &user_dirs, project.path(), &mut lock);
        }
    }

    fn single_remote_egress_lock(
        load: &VerifiedLoad,
        version: &str,
        record: Option<crate::EgressLockRecord>,
    ) -> LockFile {
        let ProviderLoadSource::Remote { source } = load.identity().source() else {
            panic!("test load must have a remote source");
        };
        let entry = LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::Version {
                source: registry_source(source.as_str()),
                version: version.into(),
                constraint: Some(format!("={version}")),
            },
            sha256: load.artifact().sha256().into(),
            registry: None,
        };
        let mut lock = LockFile::default();
        if let Some(record) = record {
            lock.egress
                .insert(EgressArtifactKey::from_entry(&entry), record);
        }
        lock.provider.push(entry);
        lock
    }

    fn initialize_signed_registry_version_bump(
        previous_load: &VerifiedLoad,
        current_load: &VerifiedLoad,
    ) {
        let previous_declaration = crate::VerifiedEgressDeclaration::read(previous_load).unwrap();
        let previous_record =
            crate::EgressLockRecord::carina_rs_signed(previous_declaration.patterns().clone());
        let previous = single_remote_egress_lock(previous_load, "1.0.0", Some(previous_record));
        let mut current = single_remote_egress_lock(current_load, "1.0.1", None);
        let declaration = crate::VerifiedEgressDeclaration::read(current_load).unwrap();
        let signed = current_load
            .carina_rs_signed()
            .expect("the registry fixture load must mint signed evidence");
        let mut initialized = InitializedEgressDeclarations::default();

        initialize_resolved_egress_with(
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ResolvedEgressDeclaration {
                declaration,
                signed: Some(signed),
            },
            &previous,
            &mut current,
            LockMode::Normal,
            &mut initialized,
            &mut |_| panic!("signed registry egress must not request explicit consent"),
        )
        .unwrap();
    }

    #[test]
    fn remote_version_bump_displays_changed_unchanged_and_removed_egress_hosts() {
        const CHILD_ENV: &str = "CARINA_TEST_REMOTE_EGRESS_VERSION_BUMP_DISPLAY";
        const TEST_NAME: &str = "provider_resolver::tests::remote_version_bump_displays_changed_unchanged_and_removed_egress_hosts";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([TEST_NAME, "--exact", "--nocapture"])
                .env(CHILD_ENV, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "child test failed: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains("  + added.remote.example.com"), "{stdout}");
            assert!(
                stdout.contains("  - removed.remote.example.com"),
                "{stdout}"
            );
            assert!(
                stdout.contains("Provider source carina-rs/aws: egress hosts unchanged"),
                "{stdout}"
            );
            assert!(stdout.contains("  - removed.empty.example.com"), "{stdout}");
            return;
        }

        let changed_previous =
            signed_registry_egress_load(&["removed.remote.example.com"], "changed-previous");
        let changed_current =
            signed_registry_egress_load(&["added.remote.example.com"], "changed-current");
        initialize_signed_registry_version_bump(&changed_previous, &changed_current);

        let unchanged_previous =
            signed_registry_egress_load(&["same.remote.example.com"], "unchanged-previous");
        let unchanged_current =
            signed_registry_egress_load(&["same.remote.example.com"], "unchanged-current");
        initialize_signed_registry_version_bump(&unchanged_previous, &unchanged_current);

        let emptied_previous =
            signed_registry_egress_load(&["removed.empty.example.com"], "emptied-previous");
        let emptied_current = signed_registry_egress_load(&[], "emptied-current");
        initialize_signed_registry_version_bump(&emptied_previous, &emptied_current);
    }

    fn duplicate_remote_egress_lock(source: &str, loads: [&VerifiedLoad; 2]) -> LockFile {
        let mut lock = LockFile::default();
        for (index, load) in loads.into_iter().enumerate() {
            lock.provider.push(LockEntry {
                name: format!("mock-{index}"),
                kind: LockEntryKind::Version {
                    source: registry_source(source),
                    version: format!("1.0.{index}"),
                    constraint: Some(format!("=1.0.{index}")),
                },
                sha256: load.artifact().sha256().into(),
                registry: None,
            });
            let declaration = crate::VerifiedEgressDeclaration::read(load).unwrap();
            let key = EgressArtifactKey::from_entry(lock.provider.last().unwrap());
            lock.egress.insert(
                key,
                crate::EgressLockRecord::explicit(declaration.patterns().clone()),
            );
        }
        lock
    }

    #[test]
    fn duplicate_remote_source_egress_records_load_by_artifact_sha256() {
        let source = "example/widget";
        let first = remote_egress_load(source, &["first.example.com"], "first");
        let second = remote_egress_load(source, &["second.example.com"], "second");
        let lock = duplicate_remote_egress_lock(source, [&first, &second]);
        let project = tempfile::tempdir().unwrap();

        for (constraint, expected_sha256) in [
            ("=1.0.0", first.artifact().sha256()),
            ("=1.0.1", second.artifact().sha256()),
        ] {
            let config = versioned_config(source, constraint);
            let remote_source = provider_source(source);
            let selection = select_locked_artifact(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                &config.loading_projection(),
                &remote_source,
                &lock,
            )
            .unwrap()
            .expect("each configured version selects its own lock entry");
            assert_eq!(selection.lock_entry.sha256, expected_sha256);
        }

        lock.save(&provider_lock_path(project.path())).unwrap();

        for (load, allowed, denied) in [
            (&first, "first.example.com", "second.example.com"),
            (&second, "second.example.com", "first.example.com"),
        ] {
            let locked = load_locked_egress(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                load,
            )
            .unwrap()
            .expect("each artifact has its own egress record");
            let declaration = crate::VerifiedEgressDeclaration::read(load).unwrap();
            let consented =
                crate::ConsentedEgress::from_lock(Some(&locked), declaration, None).unwrap();

            assert!(consented.allows(allowed));
            assert!(!consented.allows(denied));
        }
    }

    fn initialize_duplicate_remote_declarations(loads: [&VerifiedLoad; 2]) -> (usize, LockFile) {
        let ProviderLoadSource::Remote { source } = loads[0].identity().source() else {
            panic!("test load must have a remote source");
        };
        let source = source.to_string();
        let mut lock = duplicate_remote_egress_lock(&source, loads);
        lock.egress.clear();
        let previous = lock.clone();
        let mut initialized = InitializedEgressDeclarations::default();
        let mut prompts = 0;
        let mut prompt = |source: &crate::CanonicalSource| {
            prompts += 1;
            let mut answer = std::io::Cursor::new(b"yes\n");
            crate::egress::prompt_for_explicit_consent(source, &mut answer, &mut Vec::new())
                .unwrap()
                .ok_or_else(|| ResolveAllError::Other("test prompt refused consent".into()))
        };

        for load in loads {
            let declaration = crate::VerifiedEgressDeclaration::read(load).unwrap();
            initialize_resolved_egress_with(
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
                ResolvedEgressDeclaration {
                    declaration,
                    signed: None,
                },
                &previous,
                &mut lock,
                LockMode::Normal,
                &mut initialized,
                &mut prompt,
            )
            .unwrap();
        }
        (prompts, lock)
    }

    #[test]
    fn init_requests_consent_for_each_distinct_declaration_of_one_source() {
        let source = "example/widget";
        let first = remote_egress_load(source, &["first.example.com"], "first");
        let second = remote_egress_load(source, &["second.example.com"], "second");

        let (prompts, lock) = initialize_duplicate_remote_declarations([&first, &second]);

        assert_eq!(prompts, 2);
        assert_eq!(lock.egress.len(), 2);
        assert_eq!(
            lock.to_toml_string()
                .unwrap()
                .matches("[provider.egress]")
                .count(),
            2
        );
    }

    #[test]
    fn init_requests_consent_once_for_identical_declarations_of_one_source() {
        let source = "example/widget";
        let first = remote_egress_load(source, &["same.example.com"], "first");
        let second = remote_egress_load(source, &["same.example.com"], "second");

        let (prompts, lock) = initialize_duplicate_remote_declarations([&first, &second]);

        assert_eq!(prompts, 1);
        assert_eq!(lock.egress.len(), 2);
        assert_eq!(
            lock.to_toml_string()
                .unwrap()
                .matches("[provider.egress]")
                .count(),
            2
        );
    }

    #[test]
    fn empty_egress_declaration_serializes_as_empty_array() {
        let input = r#"version = 6

[[provider]]
name = "test"
source = "file:///tmp/my-provider.wasm"
mode = "file"
sha256 = "abc"

[provider.egress]
consent = "explicit"
hosts = []
"#;
        let lock = LockFile::from_toml_str(input, Path::new("carina-providers.lock")).unwrap();
        let serialized = lock.to_toml_string().unwrap();
        assert!(serialized.contains("hosts = []"), "{serialized}");
    }

    #[test]
    fn invalid_egress_host_is_retained_as_entry_local_no_consent_state() {
        let input = r#"version = 6

[[provider]]
name = "test"
source = "file:///tmp/my-provider.wasm"
mode = "file"
sha256 = "abc"

[provider.egress]
consent = "explicit"
hosts = ["*.com"]
"#;
        let lock = LockFile::from_toml_str(input, Path::new("carina-providers.lock")).unwrap();
        let artifact_key = EgressArtifactKey::from_entry(&lock.provider[0]);
        let record = lock
            .egress
            .get(&artifact_key)
            .expect("the invalid record remains attached to its provider entry");
        assert!(record.hosts().is_none());

        let serialized = lock.to_toml_string().unwrap();
        assert!(serialized.contains("\"*.com\""), "{serialized}");
    }

    #[test]
    fn file_egress_records_do_not_cross_match_cwd_and_project_relative_sources() {
        const CHILD_ENV: &str = "CARINA_TEST_FILE_EGRESS_SOURCE_COORDINATES";
        const TEST_NAME: &str = "provider_resolver::tests::file_egress_records_do_not_cross_match_cwd_and_project_relative_sources";

        if std::env::var_os(CHILD_ENV).is_none() {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir(root.path().join("project")).unwrap();
            fs::write(root.path().join("mock-http.wasm"), b"provider a").unwrap();
            fs::write(root.path().join("project/mock-http.wasm"), b"provider b").unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([TEST_NAME, "--exact", "--nocapture"])
                .current_dir(root.path())
                .env(CHILD_ENV, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "child test failed: {output:?}");
            return;
        }

        let project_dir = Path::new("project");
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "provider-a".into(),
            kind: LockEntryKind::File {
                source: test_file_source("file://mock-http.wasm"),
            },
            sha256: "provider-a-sha256".into(),
            registry: None,
        });
        lock.upsert(LockEntry {
            name: "provider-b".into(),
            kind: LockEntryKind::File {
                source: test_file_source("file://project/mock-http.wasm"),
            },
            sha256: "provider-b-sha256".into(),
            registry: None,
        });

        let provider_a_pattern = crate::HostPattern::parse("a.example.com").unwrap();
        let provider_a_key = EgressArtifactKey::from_entry(&lock.provider[0]);
        lock.egress.insert(
            provider_a_key.clone(),
            crate::EgressLockRecord::explicit(BTreeSet::from([provider_a_pattern.clone()])),
        );

        let mut component = wasm_encoder::Component::new();
        component.section(&wasm_encoder::CustomSection {
            name: Cow::Borrowed("carina:egress"),
            data: Cow::Borrowed(br#"{"version":1,"hosts":["b.example.com"]}"#),
        });
        let identity = ProviderLoadIdentity::new(
            "provider-b".into(),
            ProviderTrust::untrusted(),
            ProviderLoadSource::local_file(
                &ResolvedPath::new("project/mock-http.wasm").unwrap(),
                carina_core::paths::DisplayPath::new("project/mock-http.wasm").unwrap(),
            ),
        );
        let load = VerifiedLoad::for_test(component.finish(), identity);
        let declaration = crate::VerifiedEgressDeclaration::read(&load).unwrap();
        let mut answer = std::io::Cursor::new(b"yes\n");
        let given = crate::egress::prompt_for_explicit_consent(
            declaration.source(),
            &mut answer,
            &mut Vec::new(),
        )
        .unwrap()
        .unwrap();
        let consent =
            crate::EgressConsent::Explicit(crate::ExplicitConsent::granted(&declaration, given));

        lock.record_egress_consent(
            &declaration,
            consent,
            &carina_core::paths::ResolvedPath::new(project_dir).unwrap(),
        )
        .unwrap();

        assert_eq!(
            lock.egress.get(&provider_a_key).unwrap().hosts().unwrap(),
            &BTreeSet::from([provider_a_pattern])
        );
        let provider_b_key = EgressArtifactKey::from_entry(&lock.provider[1]);
        assert_eq!(
            lock.egress.get(&provider_b_key).unwrap().hosts().unwrap(),
            declaration.patterns()
        );
    }

    #[test]
    fn egress_diff_marks_any_depth_patterns_prominently() {
        let any_depth = crate::HostPattern::parse("**.example.com").unwrap();
        let exact = crate::HostPattern::parse("api.example.com").unwrap();

        assert_eq!(
            egress_diff_line('+', &any_depth),
            "  + **.example.com  [ANY DEPTH — review carefully]"
        );
        assert_eq!(egress_diff_line('-', &exact), "  - api.example.com");
    }

    #[test]
    fn egress_lock_subtable_denies_unknown_fields() {
        let input = r#"version = 6

[[provider]]
name = "test"
source = "file:///tmp/my-provider.wasm"
mode = "file"
sha256 = "abc"

[provider.egress]
consent = "explicit"
hosts = []
unexpected = true
"#;
        assert!(matches!(
            LockFile::from_toml_str(input, Path::new("carina-providers.lock")),
            Err(LockFileError::Parse { .. })
        ));
    }

    #[test]
    fn misspelled_egress_subtable_is_ignored_and_fails_closed() {
        let input = r#"version = 6

[[provider]]
name = "test"
source = "file:///tmp/my-provider.wasm"
mode = "file"
sha256 = "abc"

[provider.egres]
consent = "explicit"
hosts = ["api.example.com"]
"#;
        let lock = LockFile::from_toml_str(input, Path::new("carina-providers.lock")).unwrap();

        assert!(lock.egress.is_empty());
    }

    #[test]
    fn missing_egress_subtable_has_no_consent() {
        let without_egress = r#"version = 6

[[provider]]
name = "test"
source = "file:///tmp/my-provider.wasm"
mode = "file"
sha256 = "abc"
"#;
        let current =
            LockFile::from_toml_str(without_egress, Path::new("carina-providers.lock")).unwrap();
        assert!(current.egress.is_empty());
    }

    /// A lock file with an unknown or missing `mode` tag fails to parse instead
    /// of being silently accepted. That's the type-level replacement for the
    /// runtime validator removed with #2028's fix — there is no more flat shape
    /// the loader has to defend against.
    #[test]
    fn load_rejects_untagged_entry() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        fs::write(
            &lock_path,
            r#"version = 6

[[provider]]
name = "awscc"
source = "github.com/carina-rs/carina-provider-awscc"
version = "0.5.2"
sha256 = "abc"
"#,
        )
        .unwrap();

        let err = load_lock_file_for_test(&lock_path)
            .expect_err("entry without a mode tag must not parse as any variant");
        let rendered = err.to_string();
        assert!(
            rendered.to_lowercase().contains("parse")
                || rendered.contains("carina init")
                || rendered.contains("mode"),
            "error should explain the parse failure: {err}"
        );
    }

    #[test]
    fn lock_load_rejects_set_shaped_unpinned_yanks() {
        let error = LockFile::from_toml_str(
            r#"version = 6

[unpinned_registry_yanks]
"carina-rs/aws" = ["0.4.0"]
"#,
            Path::new("carina-providers.lock"),
        )
        .expect_err("the removed set-shaped pending field must not be accepted");

        assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
        let rendered = error.to_string();
        assert!(rendered.contains("unknown field"), "{rendered}");
        assert!(rendered.contains("unpinned_registry_yanks"), "{rendered}");
        assert!(
            rendered.contains("unpinned_registry_ratchets"),
            "{rendered}"
        );
    }

    #[test]
    fn resolve_parent_normalizes_empty_parent_to_current_directory() {
        assert_eq!(
            resolve_parent(Path::new("carina-providers.lock")),
            Path::new(".")
        );
        assert_eq!(
            resolve_parent(Path::new("locks/carina-providers.lock")),
            Path::new("locks")
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_creates_temporary_file_in_target_directory() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let expected_parent = carina_core::paths::CanonicalPath::new(dir.path()).unwrap();
        let hook_parent = expected_parent.clone();

        with_lock_file_rename_hook(
            move |staged, target| {
                let parent = target
                    .parent()
                    .ok_or_else(|| io::Error::other("lock file has no parent"))?;
                assert_eq!(parent.identity(), hook_parent);
                assert_eq!(staged.metadata()?.dev(), parent.metadata()?.dev());
                assert!(parent.entries()?.iter().any(|entry| {
                    entry.display().file_name().is_some_and(|name| {
                        name.to_string_lossy()
                            .starts_with(".carina-providers.lock.tmp.")
                    })
                }));
                Ok(())
            },
            || LockFile::default().save(&lock_path),
        )
        .expect("save must stage its temporary file in the target directory");

        load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(
            carina_core::paths::CanonicalPath::new(lock_path.parent().unwrap()).unwrap(),
            expected_parent
        );
    }

    #[test]
    fn lock_file_save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");

        let mut lock = LockFile::default();
        lock.upsert(version_entry("carina-rs/awscc", "0.1.0"));

        lock.save(&lock_path).unwrap();
        let loaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(loaded.provider.len(), 1);
        assert_eq!(loaded.provider[0].name, "awscc");
    }

    #[test]
    fn lock_file_save_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");

        LockFile::default().save(&lock_path).unwrap();

        let mut entries = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("carina-providers.lock")]
        );
    }

    #[test]
    fn lock_file_save_replaces_existing_contents_with_complete_document() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let old_content = LockFile::default().to_toml_string().unwrap();
        fs::write(&lock_path, old_content).unwrap();

        let mut new_lock = LockFile::default();
        new_lock.upsert(version_entry("carina-rs/awscc", "0.2.0"));
        let expected = new_lock.to_toml_string().unwrap();

        new_lock.save(&lock_path).unwrap();

        assert_eq!(fs::read_to_string(&lock_path).unwrap(), expected);
        let loaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(loaded.provider.len(), 1);
        assert_eq!(
            loaded.provider[0].kind.resolved_version().as_deref(),
            Some("0.2.0")
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_new_file_uses_umask_adjusted_default_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let probe_path = dir.path().join("fs-write-mode-probe");
        let lock_path = dir.path().join("carina-providers.lock");

        // Observe the process umask through the same creation behavior as the
        // pre-atomic fs::write implementation instead of assuming 0o022.
        fs::write(&probe_path, b"").unwrap();
        let expected_mode = fs::metadata(&probe_path).unwrap().permissions().mode() & 0o777;

        LockFile::default().save(&lock_path).unwrap();

        let actual_mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            actual_mode, expected_mode,
            "a newly created lock file must retain fs::write's umask-adjusted mode"
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_preserves_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        fs::write(&lock_path, b"old contents").unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o640)).unwrap();

        LockFile::default().save(&lock_path).unwrap();

        let actual_mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            actual_mode, 0o640,
            "replacing a lock file must preserve its existing mode"
        );
    }

    // Atomic rename can replace a read-only file because replacement permission
    // belongs to its directory, unlike fs::write. This is inherent to atomic
    // replacement, and the target mode must remain preserved.
    #[cfg(unix)]
    #[test]
    fn lock_file_save_replaces_read_only_target_and_preserves_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");

        let mut original = LockFile::default();
        original.upsert(version_entry("carina-rs/awscc", "0.1.0"));
        original.save(&lock_path).unwrap();
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o444)).unwrap();

        let mut replacement = LockFile::default();
        replacement.upsert(version_entry("carina-rs/awscc", "0.2.0"));
        let expected = replacement.to_toml_string().unwrap();

        replacement
            .save(&lock_path)
            .expect("atomic save must replace a read-only target");

        assert_eq!(fs::read_to_string(&lock_path).unwrap(), expected);
        let actual_mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            actual_mode, 0o444,
            "replacing a read-only lock file must preserve its mode"
        );
        let loaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(loaded.provider.len(), 1);
        assert_eq!(
            loaded.provider[0].kind.resolved_version().as_deref(),
            Some("0.2.0")
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_follows_existing_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let link_dir = dir.path().join("links");
        let target_dir = dir.path().join("targets");
        fs::create_dir(&link_dir).unwrap();
        fs::create_dir(&target_dir).unwrap();
        let link_path = link_dir.join("carina-providers.lock");
        let target_path = target_dir.join("carina-providers.lock");

        LockFile::default().save(&target_path).unwrap();
        symlink(&target_path, &link_path).unwrap();

        let mut replacement = LockFile::default();
        replacement.upsert(version_entry("carina-rs/awscc", "0.2.0"));
        let expected = replacement.to_toml_string().unwrap();
        replacement.save(&link_path).unwrap();

        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "save through a symlink must not replace the link itself"
        );
        assert_eq!(fs::read_to_string(&target_path).unwrap(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_symlink_rename_failure_hides_target_and_cleans_stage() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("real");
        fs::create_dir(&target_dir).unwrap();
        let target = target_dir.join("target.lock");
        fs::write(&target, "original lock").unwrap();
        let link = dir.path().join("link.lock");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = with_lock_file_rename_hook(
            |_, _| Err(io::Error::from_raw_os_error(libc::EACCES)),
            || LockFile::default().save(&link),
        )
        .unwrap_err();
        let message = error.to_string();
        assert_eq!(
            message,
            format!(
                "Failed to replace provider lock file at {}: {}",
                link.display(),
                io::Error::from_raw_os_error(libc::EACCES),
            ),
        );
        assert!(message.contains(&link.display().to_string()), "{message}");
        assert!(
            !message.contains(&target_dir.display().to_string()),
            "{message}"
        );
        assert!(!format!("{error:?}").contains(&target_dir.display().to_string()));
        assert_eq!(fs::read_to_string(&target).unwrap(), "original lock");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_follows_dangling_relative_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let link_dir = dir.path().join("links");
        let target_dir = dir.path().join("targets");
        fs::create_dir(&link_dir).unwrap();
        fs::create_dir(&target_dir).unwrap();
        let link_path = link_dir.join("carina-providers.lock");
        let target_path = target_dir.join("carina-providers.lock");
        symlink(Path::new("../targets/carina-providers.lock"), &link_path).unwrap();

        let mut lock = LockFile::default();
        lock.upsert(version_entry("carina-rs/awscc", "0.2.0"));
        let expected = lock.to_toml_string().unwrap();
        lock.save(&link_path).unwrap();

        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "save through a dangling symlink must not replace the link itself"
        );
        assert_eq!(fs::read_to_string(&target_path).unwrap(), expected);
        load_lock_file_for_test(&target_path).unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_follows_dangling_multihop_relative_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let link_dir = dir.path().join("links");
        let target_dir = dir.path().join("targets");
        fs::create_dir(&link_dir).unwrap();
        fs::create_dir(&target_dir).unwrap();
        let top_path = dir.path().join("top.lock");
        let middle_path = link_dir.join("mid.lock");
        let missing_path = target_dir.join("missing.lock");
        symlink(Path::new("links/mid.lock"), &top_path).unwrap();
        symlink(Path::new("../targets/missing.lock"), &middle_path).unwrap();
        assert!(!missing_path.exists());

        let mut lock = LockFile::default();
        lock.upsert(version_entry("carina-rs/awscc", "0.2.0"));
        let expected = lock.to_toml_string().unwrap();
        lock.save(&top_path).unwrap();

        assert!(
            fs::symlink_metadata(&top_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "save must preserve the top-level symlink"
        );
        assert!(
            fs::symlink_metadata(&middle_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "save must preserve every intermediate symlink"
        );
        assert_eq!(fs::read_to_string(&missing_path).unwrap(), expected);
        load_lock_file_for_test(&top_path).unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_rejects_dangling_symlink_cycle_without_temporary_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let a_path = dir.path().join("a.lock");
        let b_path = dir.path().join("b.lock");
        symlink(Path::new("b.lock"), &a_path).unwrap();
        symlink(Path::new("a.lock"), &b_path).unwrap();
        let filesystem_loop_kind = carina_core::paths::CanonicalPath::new(&a_path)
            .expect_err("the operating system must reject a symlink cycle")
            .kind();

        let error = LockFile::default()
            .save(&a_path)
            .expect_err("a dangling symlink cycle must not be followed forever");

        assert_eq!(error.kind(), filesystem_loop_kind);
        let mut entries = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(
            entries,
            vec![
                std::ffi::OsString::from("a.lock"),
                std::ffi::OsString::from("b.lock")
            ],
            "a rejected cycle must not leave a temporary file"
        );
    }

    #[test]
    fn lock_file_save_failure_preserves_original_complete_document() {
        const INJECTED_ERROR: &str = "injected lock-file rename failure";

        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");

        let mut original = LockFile::default();
        original.upsert(version_entry("carina-rs/awscc", "0.1.0"));
        let original_content = original.to_toml_string().unwrap();
        fs::write(&lock_path, &original_content).unwrap();

        let mut replacement = LockFile::default();
        replacement.upsert(version_entry("carina-rs/awscc", "0.2.0"));
        let expected_temporary_content = replacement.to_toml_string().unwrap();
        let expected_target = lock_path.clone();

        let save_error = with_lock_file_rename_hook(
            move |temporary_path, target_path| {
                if target_path.source_label() != expected_target {
                    return Err(io::Error::other(format!(
                        "rename target {} differs from expected {}",
                        target_path.display(),
                        expected_target.display()
                    )));
                }
                use std::io::Seek;
                temporary_path.rewind()?;
                let mut staged_content = String::new();
                temporary_path.read_to_string(&mut staged_content)?;
                if staged_content != expected_temporary_content {
                    return Err(io::Error::other(
                        "temporary file did not contain the complete replacement document",
                    ));
                }
                Err(io::Error::other(INJECTED_ERROR))
            },
            || replacement.save(&lock_path),
        )
        .expect_err("the injected rename failure must make save fail");

        assert_eq!(save_error.kind(), io::ErrorKind::Other);
        assert_eq!(
            save_error.to_string(),
            format!(
                "Failed to replace provider lock file at {}: {}",
                lock_path.display(),
                INJECTED_ERROR,
            )
        );
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), original_content);
        load_lock_file_for_test(&lock_path)
            .expect("the preserved lock file must remain parseable")
            .expect("the preserved lock file must still exist");

        let mut entries = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("carina-providers.lock")],
            "a failed save must not leave a temporary file"
        );
    }

    #[test]
    fn registry_sequence_anchor_notice_is_suppressed_when_save_fails() {
        const CHILD_ENV: &str = "CARINA_TEST_SEQUENCE_ANCHOR_SAVE_FAILURE_NOTICE";
        const TEST_NAME: &str = "provider_resolver::tests::registry_sequence_anchor_notice_is_suppressed_when_save_fails";

        if std::env::var_os(CHILD_ENV).is_some() {
            let project = tempfile::tempdir().unwrap();
            let install_lock = ProviderInstallLock::acquire(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            )
            .unwrap();
            let mut lock = install_lock.guard_lock_file_for_test(LockFile::default());
            let source = registry_source("carina-rs/aws");
            let source_key = source.source_key();
            let listing = RegistryVersions {
                sequence: Some(7),
                valid_until: None,
                versions: Vec::new(),
            };
            {
                let mut persistent = PersistentLockFile::new(&mut lock);
                let validated_sequence = persistent
                    .validate_and_record_registry_listing(&source, &source_key, &listing)
                    .unwrap();
                persistent
                    .upsert_registry_provider(RegistryProviderLockEntry {
                        name: "aws".into(),
                        source: source_key,
                        kind: LockEntryKind::Version {
                            source: source.clone(),
                            version: "0.5.0".into(),
                            constraint: None,
                        },
                        sha256: "fixture-sha256".into(),
                        registry: resolved_registry(
                            "registry.carina-rs.dev",
                            "https://registry.carina-rs.dev/v1/providers/",
                        ),
                        validated_sequence,
                    })
                    .unwrap();
            }

            let save_error = with_lock_file_rename_hook(
                |_, _| Err(io::Error::other("injected anchor save failure")),
                || lock.save(),
            )
            .expect_err("the injected rename failure must make save fail");
            assert!(
                save_error
                    .to_string()
                    .contains("Failed to replace provider lock file at"),
                "{save_error}"
            );
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([TEST_NAME, "--exact", "--nocapture"])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "child test failed: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            !stderr.contains("carina: established registry sequence anchor"),
            "{stderr}"
        );
    }

    #[test]
    fn registry_sequence_reset_pending_survives_failed_final_save() {
        let project = tempfile::tempdir().unwrap();
        let lock_path = project.path().join("carina-providers.lock");
        let mut initial =
            lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        initial
            .prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        initial.save(&lock_path).unwrap();

        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut lock = install_lock.load_lock_file_or_default().unwrap();
        let source = registry_source("carina-rs/aws");
        let source_key = source.source_key();
        let listing = RegistryVersions {
            sequence: Some(11),
            valid_until: Some("2999-01-01T00:00:00Z".into()),
            versions: Vec::new(),
        };
        {
            let mut persistent = PersistentLockFile::new(&mut lock);
            let validated_sequence = persistent
                .validate_and_record_registry_listing(&source, &source_key, &listing)
                .unwrap();
            persistent
                .upsert_registry_provider(RegistryProviderLockEntry {
                    name: "aws".into(),
                    source: source_key,
                    kind: LockEntryKind::Version {
                        source: source.clone(),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: "fixture-sha256".into(),
                    registry: resolved_registry(
                        "registry.carina-rs.dev",
                        "https://registry.carina-rs.dev/v1/providers/",
                    ),
                    validated_sequence,
                })
                .unwrap();
        }

        with_lock_file_rename_hook(
            |_, _| Err(io::Error::other("injected final save failure")),
            || lock.save(),
        )
        .expect_err("the injected final save failure must prevent marker consumption");
        drop(lock);

        let reloaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(
            reloaded.registry_sequence_previous_state("carina-rs/aws"),
            RegistrySequencePreviousState::ResetPending
        );
        assert_eq!(
            reloaded
                .known_registry_ratchets("carina-rs/aws")
                .unwrap()
                .sequence
                .value(),
            Some(11),
            "the successful intermediate observation save must remain durable"
        );
    }

    #[test]
    fn registry_sequence_notice_has_one_owner_across_intermediate_ratchet_saves() {
        const CHILD_ENV: &str = "CARINA_TEST_SEQUENCE_NOTICE_RATCHET_SAVE";
        const TEST_NAME: &str = "provider_resolver::tests::registry_sequence_notice_has_one_owner_across_intermediate_ratchet_saves";
        const NOTICE: &str = "carina: established registry sequence anchor for carina-rs/aws: 7";

        if let Ok(scenario) = std::env::var(CHILD_ENV) {
            let project = tempfile::tempdir().unwrap();
            let install_lock = ProviderInstallLock::acquire(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            )
            .unwrap();
            let mut lock = install_lock.guard_lock_file_for_test(LockFile::default());
            let source = registry_source("carina-rs/aws");
            let source_key = source.source_key();
            let listing = RegistryVersions {
                sequence: Some(7),
                valid_until: None,
                versions: Vec::new(),
            };
            {
                let mut persistent = PersistentLockFile::new(&mut lock);
                let validated_sequence = persistent
                    .validate_and_record_registry_listing(&source, &source_key, &listing)
                    .unwrap();
                persistent
                    .upsert_registry_provider(RegistryProviderLockEntry {
                        name: "aws".into(),
                        source: source_key.clone(),
                        kind: LockEntryKind::Version {
                            source: source.clone(),
                            version: "0.5.0".into(),
                            constraint: None,
                        },
                        sha256: "fixture-sha256".into(),
                        registry: resolved_registry(
                            "registry.carina-rs.dev",
                            "https://registry.carina-rs.dev/v1/providers/",
                        ),
                        validated_sequence,
                    })
                    .unwrap();
            }

            match scenario.as_str() {
                "sole-owner" => {
                    let mut persisted = lock.clone_for_save();
                    persisted.save().unwrap();
                    lock.save().unwrap();
                }
                "success" => {
                    PersistentLockFile::new(&mut lock)
                        .persist_registry_ratchets(&source_key, "test", |_| Ok(()))
                        .unwrap();
                    lock.save().unwrap();
                }
                "failure-only" | "failure-recovery" => {
                    let error = with_lock_file_rename_hook(
                        |_, _| Err(io::Error::other("injected intermediate save failure")),
                        || {
                            PersistentLockFile::new(&mut lock).persist_registry_ratchets(
                                &source_key,
                                "test",
                                |_| Ok(()),
                            )
                        },
                    )
                    .expect_err("the injected intermediate save failure must be reported");
                    assert!(
                        error.contains("Failed to replace provider lock file at"),
                        "{error}"
                    );
                    if scenario == "failure-recovery" {
                        lock.save().unwrap();
                    }
                }
                other => panic!("unknown child scenario: {other}"),
            }
            return;
        }

        for (scenario, expected_notices) in [
            ("sole-owner", 1),
            ("success", 1),
            ("failure-only", 0),
            ("failure-recovery", 1),
        ] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([TEST_NAME, "--exact", "--nocapture"])
                .env(CHILD_ENV, scenario)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{scenario} child test failed: {output:?}"
            );
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(
                stderr.matches(NOTICE).count(),
                expected_notices,
                "{scenario}: {stderr}"
            );
        }
    }

    #[test]
    fn two_provider_configs_sharing_registry_source_queue_one_sequence_notice() {
        const CHILD_ENV: &str = "CARINA_TEST_SHARED_SOURCE_SEQUENCE_NOTICE";
        const TEST_NAME: &str = "provider_resolver::tests::two_provider_configs_sharing_registry_source_queue_one_sequence_notice";
        const NOTICE: &str = "carina: established registry sequence anchor for carina-rs/aws: 7";

        if std::env::var_os(CHILD_ENV).is_some() {
            const ARTIFACT: &[u8] = b"shared registry source fixture";

            let user_dirs = carina_core::TestUserDirs::new();
            let project = tempfile::tempdir().unwrap();
            let shasum = sha256_bytes(ARTIFACT);
            let http = registry_http_with_listing(
                ARTIFACT,
                &shasum,
                r#"{"sequence":7,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
            );
            let mut primary = provider_config("carina-rs/aws", None);
            primary.name = "aws-primary".into();
            let mut alias = provider_config("carina-rs/aws", None);
            alias.name = "aws-alias".into();

            resolve_all_with_http(
                &user_dirs,
                project.path(),
                &loading_configs(&[primary, alias]),
                LockMode::Normal,
                &http,
            )
            .unwrap();
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([TEST_NAME, "--exact", "--nocapture"])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "child test failed: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.matches(NOTICE).count(), 1, "{stderr}");
    }

    #[test]
    fn lock_file_save_accepts_parentless_relative_path() {
        const CHILD_ENV: &str = "CARINA_TEST_PARENTLESS_LOCK_SAVE";
        const TEST_NAME: &str =
            "provider_resolver::tests::lock_file_save_accepts_parentless_relative_path";

        let lock_path = Path::new("carina-providers.lock");
        let lock = LockFile::default();
        let expected = lock.to_toml_string().unwrap();

        if std::env::var_os(CHILD_ENV).is_some() {
            lock.save(lock_path).unwrap();
            assert_eq!(fs::read_to_string(lock_path).unwrap(), expected);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([TEST_NAME, "--exact", "--nocapture"])
            .env(CHILD_ENV, "1")
            .current_dir(dir.path())
            .output()
            .unwrap();

        assert!(output.status.success(), "child test failed: {output:?}");
        assert_eq!(
            fs::read_to_string(dir.path().join(lock_path)).unwrap(),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_file_save_replaces_target_inode() {
        use std::os::unix::fs::MetadataExt;

        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let old_content = LockFile::default().to_toml_string().unwrap();
        fs::write(&lock_path, old_content).unwrap();
        let old_inode = fs::metadata(&lock_path).unwrap().ino();

        let mut new_lock = LockFile::default();
        new_lock.upsert(version_entry("carina-rs/awscc", "0.2.0"));
        new_lock.save(&lock_path).unwrap();

        let new_inode = fs::metadata(&lock_path).unwrap().ino();
        assert_ne!(
            old_inode, new_inode,
            "save must replace the target instead of truncating it in place"
        );
        load_lock_file_for_test(&lock_path).unwrap().unwrap();
    }

    #[test]
    fn lock_load_rejects_newer_format_with_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let found = LockFile::CURRENT_VERSION + 1;
        fs::write(
            &lock_path,
            format!(
                "version = {found}\n\n[[provider]]\nmode = \"a-future-mode-current-carina-cannot-parse\"\n"
            ),
        )
        .unwrap();

        let error = load_lock_file_for_test(&lock_path).unwrap_err();
        assert!(matches!(
            error,
            LockFileError::VersionTooNew {
                found: actual,
                supported: LockFile::CURRENT_VERSION,
            } if actual == found
        ));
    }

    #[test]
    fn lock_load_rejects_unsupported_version_before_decoding_provider_shape() {
        let path = Path::new("project/carina-providers.lock");
        for (found, content) in [
            (4, "version = 4\n[provider]\nname = 'x'\n"),
            (5, "version = 5\nprovider = 'x'\n"),
            (5, "version = 5\nprovider = {}\n"),
        ] {
            let error = LockFile::from_toml_str(content, path).unwrap_err();
            assert!(
                matches!(
                    &error,
                    LockFileError::UnsupportedVersion {
                        found: actual,
                        supported: 6,
                        ..
                    } if *actual == found
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn lock_load_rejects_malformed_format6_provider_using_current_decoder() {
        let path = Path::new("project/carina-providers.lock");
        for content in [
            "version = 6\n[provider]\nname = 'x'\n",
            "version = 6\nprovider = 'x'\n",
        ] {
            let _: LockFileVersion =
                parse_lock_toml(content, path).expect("the header must accept any provider shape");
            let error = LockFile::from_toml_str(content, path).unwrap_err();
            let LockFileError::Parse {
                path: actual,
                source,
            } = error
            else {
                panic!("{error}");
            };
            assert_eq!(actual, path);
            let expected = toml::from_str::<UncheckedLockFile>(content).err().unwrap();
            assert_eq!(source.to_string(), expected.to_string());
            assert_eq!(source.span(), expected.span());
        }
    }

    #[test]
    fn lock_load_rejects_format5_with_one_migration_message() {
        let path = Path::new("project/carina-providers.lock");
        for content in [
            "version = 5\n",
            "version = 5\nprovider = []\n",
            "version = 5\n[[provider]]\nname = 'widget'\nsource = 'file://widget.wasm'\nmode = 'file'\nsha256 = 'abc'\n",
            "version = 5\n[[provider]]\nmode = 'an-old-mode'\ncredentials = 'not-a-current-credential-record'\n",
        ] {
            let error = LockFile::from_toml_str(content, path)
                .expect_err("format 5 must be rejected before decoding provider records");
            assert!(matches!(
                &error,
                LockFileError::UnsupportedVersion {
                    found: 5,
                    supported: 6,
                    ..
                }
            ));
            assert_eq!(
                error.to_string(),
                "Lock file project/carina-providers.lock uses format version 5, but this Carina reads only version 6. Carina v0.21.0 is the last release that reads format 5. Run `carina init project` with Carina v0.21.0 to rewrite it as format 6, then upgrade. If the project declares no provider to install, v0.21.0 leaves the file unchanged. In that case, if the file contains nothing but its `version` line, delete it; `carina init project` writes a new one once the project declares a provider to install. Otherwise keep its records: declare one provider temporarily, run `carina init project` with Carina v0.21.0, then remove the declaration. The temporary provider's entry stays in the lock file."
            );
        }
    }

    #[test]
    fn lock_load_accepts_format6() {
        let path = Path::new("project/carina-providers.lock");
        for content in [
            "version = 6\n",
            "version = 6\n[[provider]]\nname = 'widget'\nsource = 'file://widget.wasm'\nmode = 'file'\nsha256 = 'abc'\n",
        ] {
            let lock = LockFile::from_toml_str(content, path).unwrap();
            assert_eq!(lock.version, 6);
            let encoded = lock.to_toml_string().unwrap();
            let reloaded = LockFile::from_toml_str(&encoded, path).unwrap();
            assert_eq!(reloaded.version, 6);
            assert_eq!(reloaded.provider.len(), lock.provider.len());
        }
    }

    #[test]
    fn lock_load_rejects_versions_one_through_four() {
        let path = Path::new("project/carina-providers.lock");
        for found in 1..=4 {
            let error = LockFile::from_toml_str(&format!("version = {found}\n"), path)
                .expect_err("only the current lock format may be loaded");
            assert!(
                matches!(&error, LockFileError::UnsupportedVersion { path: actual, found: actual_found, supported: LockFile::CURRENT_VERSION, .. } if actual == path && *actual_found == found)
            );
            assert_eq!(
                error.to_string(),
                format!(
                    "Lock file project/carina-providers.lock uses format version {found}, but this Carina reads only version 6. Rewrite it with Carina v0.15.0, the last release that converts older lock formats: run `carina init project` with v0.15.0, and if it reports a required recovery command (such as `providers repin-discovery` or `providers repin-identity`), run that first, then `carina init project` again. This writes format 5; then run `carina init project` with Carina v0.21.0 to rewrite the lock as format 6, since this Carina no longer reads format 5."
                )
            );
        }
    }

    #[test]
    fn unsupported_lock_version_hint_uses_the_supplied_project_directory() {
        let dir = tempfile::tempdir().unwrap();
        let project = ResolvedPath::new(dir.path()).unwrap();
        let path = Path::new("separate-lock-location/carina-providers.lock");
        let error = LockFile::parse_toml_str("version = 3\n", path, &project).unwrap_err();
        assert!(
            matches!(&error, LockFileError::UnsupportedVersion { project_dir, .. }
            if *project_dir == project.source_label())
        );
        let init = ProjectCommand::new("init", dir.path()).to_string();
        assert_eq!(error.to_string().matches(&init).count(), 3, "{error}");
        assert!(
            !error
                .to_string()
                .contains("carina init separate-lock-location"),
            "{error}"
        );
    }

    #[test]
    fn lock_load_rejects_pre_4020_github_entries() {
        let path = Path::new("carina-providers.lock");
        for (fixture, reason, current) in [
            (
                include_str!("../tests/fixtures/rejected-github-version.toml"),
                "registry pin requires a registry source",
                include_str!("../tests/fixtures/rejected-github-version.toml").replace(
                    "mode = \"version\"",
                    "mode = \"release\"\ntag = \"v1.0.0\"\nasset_id = 42",
                ),
            ),
            (
                include_str!("../tests/fixtures/rejected-github-revision.toml"),
                "artifact_id",
                format!(
                    "{}\nartifact_id = 42\n",
                    include_str!("../tests/fixtures/rejected-github-revision.toml")
                ),
            ),
        ] {
            let error = LockFile::from_toml_str(fixture, path)
                .expect_err("GitHub locks require an exact artifact identity");
            let LockFileError::Parse { source, .. } = &error else {
                panic!("{error}")
            };
            assert!(source.to_string().contains(reason), "{error}");
            assert!(error.to_string().contains("hint:"), "{error}");
            LockFile::from_toml_str(&current, path).expect("the current pin must load");
        }
    }

    #[test]
    fn lock_load_rejects_required_legacy() {
        let path = Path::new("carina-providers.lock");
        for fixture in [
            include_str!("../tests/fixtures/rejected-provider-signer.toml"),
            include_str!("../tests/fixtures/rejected-unpinned-signer.toml"),
        ] {
            for (fixture, reason) in [
                (fixture.to_string(), "required_legacy"),
                (
                    fixture.replace("required_legacy", "required_unpinned"),
                    "legacy_certificate_identity",
                ),
            ] {
                let error = LockFile::from_toml_str(&fixture, path)
                    .expect_err("signer pins must use the current identity schema");
                let LockFileError::Parse { source, .. } = &error else {
                    panic!("{error}")
                };
                assert!(source.to_string().contains(reason), "{error}");
                assert!(error.to_string().contains("hint:"), "{error}");

                // Replace only the obsolete signer encoding, retaining all
                // other provider, host, and ratchet fields from the fixture.
                let current = fixture.lines()
                    .filter(|line| !line.starts_with("legacy_"))
                    .map(|line| if line.starts_with("signature_state =") {
                        "signature_state = \"required_current\"\nsource_oidc_issuer = \"https://token.actions.githubusercontent.com\"\nsource_repository_owner_id = \"260157389\"\nsource_repository_id = \"123\"\nstable_workflow = \"https://github.com/carina-rs/carina/.github/workflows/release.yml\""
                    } else { line })
                    .collect::<Vec<_>>().join("\n");
                LockFile::from_toml_str(&current, path).expect("the current signer must load");
            }
        }
    }

    #[test]
    fn lock_load_rejects_mismatched_source_pin_pairings() {
        for (mode, invalid_source, valid_source, fields, reason) in [
            (
                "release",
                "carina-rs/aws",
                "github.com/acme/widget",
                "version = \"1.0.0\"\ntag = \"v1.0.0\"\nasset_id = 42",
                "GitHub pin requires a GitHub source",
            ),
            (
                "revision",
                "carina-rs/aws",
                "github.com/acme/widget",
                "revision = \"main\"\nresolved_sha = \"0123456789abcdef0123456789abcdef01234567\"\nartifact_id = 42",
                "GitHub pin requires a GitHub source",
            ),
            (
                "registryrevision",
                "github.com/acme/widget",
                "carina-rs/aws",
                "revision = \"main\"\nversion = \"1.0.0\"",
                "registry pin requires a registry source",
            ),
            (
                "file",
                "carina-rs/aws",
                "file://widget.wasm",
                "",
                "file pin requires a file source",
            ),
            (
                "version",
                "file://widget.wasm",
                "carina-rs/aws",
                "version = \"1.0.0\"",
                "registry pin requires a registry source",
            ),
        ] {
            let fixture = format!(
                "version = 6\n\n[[provider]]\nname = \"widget\"\nsource = {invalid_source:?}\nmode = {mode:?}\nsha256 = \"abc\"\n{fields}\n"
            );
            let path = Path::new("carina-providers.lock");
            let error = LockFile::from_toml_str(&fixture, path)
                .expect_err("source kind must match pin mode");
            let LockFileError::Parse { source, .. } = &error else {
                panic!("{mode}: {error}")
            };
            assert!(source.to_string().contains(reason), "{mode}: {error}");
            let current = fixture.replace(invalid_source, valid_source);
            LockFile::from_toml_str(&current, path).expect("matching source kind must load");
        }
    }

    #[test]
    fn reset_pending_anchor_lock_format_is_v6() {
        assert_eq!(LockFile::CURRENT_VERSION, 6);
    }

    #[test]
    fn lock_load_rejects_undefined_version_zero_as_invalid() {
        let error = LockFile::from_toml_str("version = 0\n", Path::new("carina-providers.lock"))
            .expect_err("version zero was never a defined lock format");

        assert!(matches!(error, LockFileError::InvalidVersion { found: 0 }));
        let rendered = error.to_string();
        assert_eq!(
            rendered,
            "Lock file version 0 is not a valid lock format. Restore a valid lock from version control or backup, or preserve this file for manual recovery."
        );
    }

    #[test]
    fn lock_load_rejects_registry_entry_whose_host_record_is_absent() {
        let error = LockFile::from_toml_str(
            r#"version = 6

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "version"
version = "0.5.0"
sha256 = "abc"

[provider.registry]
resolved_hostname = "registry.carina-rs.dev"
sequence_present = false
sequence_anchor_established = false
valid_until_present = false
signature_state = "not_required"
transparency_log_present = false
"#,
            Path::new("infra/foo/carina-providers.lock"),
        )
        .expect_err("a registry entry must not outlive its host record");

        assert!(matches!(
            &error,
            LockFileError::MissingRegistryHostRecord {
                provider,
                hostname,
                ..
            } if provider == "carina-rs/aws" && hostname == "registry.carina-rs.dev"
        ));
        let rendered = error.to_string();
        assert!(rendered.contains("registry.carina-rs.dev"), "{rendered}");
        assert!(
            rendered.contains(&format!(
                "Lock file {}",
                carina_core::paths::DisplayPath::new("infra/foo/carina-providers.lock").unwrap()
            )),
            "{rendered}"
        );
        assert!(rendered.contains("host record"), "{rendered}");
        assert!(rendered.contains("must be restored"), "{rendered}");
        assert!(
            rendered.contains(&format!(
                "`carina init {}`",
                carina_core::paths::DisplayPath::new("infra/foo").unwrap()
            )),
            "{rendered}"
        );
        assert!(
            rendered.contains("re-resolve against that host"),
            "{rendered}"
        );
        assert!(
            rendered.contains("re-establish the discovery pin"),
            "{rendered}"
        );
        assert!(
            !rendered.to_ascii_lowercase().contains("delete"),
            "{rendered}"
        );
    }

    #[test]
    fn current_lock_canonicalizes_mixed_case_registry_host_keys() {
        let serialized = pending_discovery_lock_toml()
            .replace(
                "registry_host.\"registry.carina-rs.dev\"",
                "registry_host.\"Registry.Carina-RS.dev\"",
            )
            .replace(
                "resolved_hostname = \"registry.carina-rs.dev\"",
                "resolved_hostname = \"Registry.Carina-RS.dev\"",
            );

        assert!(serialized.contains("[registry_host.\"Registry.Carina-RS.dev\"]"));
        assert!(serialized.contains(
            "[[registry_host.\"Registry.Carina-RS.dev\".migration_pending_discovery_pins]]"
        ));

        let loaded = LockFile::parse_toml_str(
            &serialized,
            Path::new("carina-providers.lock"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
        .expect("decode must canonicalize a host key before validating references");
        let lock = loaded;

        assert_eq!(
            lock.registry_host
                .keys()
                .map(CanonicalRegistryHostname::as_str)
                .collect::<Vec<_>>(),
            vec!["registry.carina-rs.dev"]
        );
        assert!(matches!(
            lock.registry_host
                .get("registry.carina-rs.dev")
                .map(|host| &host.discovery),
            Some(RegistryDiscoveryPinState::MigrationPendingAuthorization(_))
        ));
        assert_eq!(
            pending_discovery_pins_in(&lock.to_toml_string().unwrap(), "registry.carina-rs.dev")
                .len(),
            1
        );
    }

    #[test]
    fn current_lock_rejects_case_colliding_registry_host_keys() {
        let serialized = pending_discovery_lock_toml()
            .replace(
                "registry_host.\"registry.carina-rs.dev\"",
                "registry_host.\"Registry.Carina-RS.dev\"",
            )
            .replace(
                "\n[[provider]]",
                r#"
[registry_host."registry.carina-rs.dev"]
discovery_pin_present = false

[[provider]]"#,
            );

        assert!(serialized.contains("[registry_host.\"Registry.Carina-RS.dev\"]"));
        assert!(serialized.contains(
            "[[registry_host.\"Registry.Carina-RS.dev\".migration_pending_discovery_pins]]"
        ));

        let error = LockFile::parse_toml_str(
            &serialized,
            Path::new("carina-providers.lock"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
        .expect_err("canonicalization must not choose between colliding host security states");

        assert!(matches!(
            &error,
            LockFileError::RegistryHostKeyConflict { hostname, .. }
                if hostname == "registry.carina-rs.dev"
        ));
        assert!(
            error.to_string().contains("multiple registry host records"),
            "{error}"
        );
    }

    #[test]
    fn pending_discovery_pin_requires_operator_authorization_before_resolution() {
        let project_dir = tempfile::tempdir().unwrap();
        let lock = LockFile::from_toml_str(
            pending_discovery_lock_toml(),
            Path::new("carina-providers.lock"),
        )
        .expect("pending discovery must keep recovery commands reachable");
        let source = registry_source("carina-rs/aws");
        let http = FakeRegistryHttp::default().json(
            "https://registry.carina-rs.dev/.well-known/carina.json",
            r#"{"providers.v1":"/v2/providers/"}"#,
        );

        let error = super::resolve_registry(
            &source,
            lock.registry_host.get("registry.carina-rs.dev"),
            &carina_core::paths::ResolvedPath::new(project_dir.path()).unwrap(),
            &http,
        )
        .expect_err("migration must not authorize consuming new discovery values");

        assert!(
            error.contains("lock-format migration requires operator authorization"),
            "{error}"
        );
        assert!(
            error.contains(
                "verifying out of band that discarding this host's legacy discovery values is intended"
            ),
            "{error}"
        );
        assert!(
            !error.contains("change to the pinned discovery values"),
            "{error}"
        );
        assert!(
            error.contains(&format!(
                "`carina providers repin-discovery registry.carina-rs.dev {}`",
                project_dir.path().display()
            )),
            "{error}"
        );
    }

    #[test]
    fn v5_single_pending_discovery_pin_loads_and_normalizes_to_an_array() {
        let serialized = r#"version = 6

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = false

[registry_host."registry.carina-rs.dev".migration_pending_discovery_pin]
api_base_url = "https://registry.carina-rs.dev/v1/providers/"
discovery_sha256 = "legacy-discovery-sha256"
"#;

        let loaded = LockFile::parse_toml_str(
            serialized,
            Path::new("carina-providers.lock"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
        .expect("v5 locks with the single-pin alias must remain readable");
        let lock = loaded;
        let normalized = lock.to_toml_string().unwrap();
        assert!(normalized.starts_with("version = 6\n"), "{normalized}");
        let normalized: toml::Value = toml::from_str(&normalized).unwrap();
        let host = normalized
            .get("registry_host")
            .and_then(|hosts| hosts.get("registry.carina-rs.dev"))
            .unwrap();

        assert!(host.get("migration_pending_discovery_pin").is_none());
        assert_eq!(
            host.get("migration_pending_discovery_pins")
                .and_then(toml::Value::as_array)
                .map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn v5_empty_pending_discovery_pin_array_is_rejected() {
        let error = LockFile::from_toml_str(
            r#"version = 6

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = false
migration_pending_discovery_pins = []
"#,
            Path::new("carina-providers.lock"),
        )
        .expect_err("migration-pending state must retain at least one legacy pin");

        assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
        assert!(
            error
                .to_string()
                .contains("migration_pending_discovery_pins must not be empty"),
            "{error}"
        );
    }

    #[test]
    fn one_registry_host_pin_round_trips_for_multiple_provider_entries() {
        let serialized = r#"version = 6

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = true

[registry_host."registry.carina-rs.dev".discovery_values]
"providers.v1" = "https://registry.carina-rs.dev/v1/providers/"

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "version"
version = "0.5.0"
sha256 = "abc"

[provider.registry]
resolved_hostname = "registry.carina-rs.dev"
sequence_present = false
sequence_anchor_established = false
valid_until_present = false
signature_state = "not_required"
transparency_log_present = false

[[provider]]
name = "random"
source = "carina-rs/random"
mode = "version"
version = "1.0.0"
sha256 = "xyz"

[provider.registry]
resolved_hostname = "registry.carina-rs.dev"
sequence_present = false
sequence_anchor_established = false
valid_until_present = false
signature_state = "not_required"
transparency_log_present = false
"#;

        let lock = LockFile::from_toml_str(serialized, Path::new("carina-providers.lock"))
            .expect("both entries should reference the one host-owned discovery pin");
        assert_eq!(lock.provider.len(), 2);
        assert_eq!(lock.registry_host.len(), 1);
        assert_eq!(
            lock.registry_host
                .get("registry.carina-rs.dev")
                .and_then(RegistryHostLock::pin_for_test),
            Some(&discovery_pin(
                "https://registry.carina-rs.dev/v1/providers/"
            ))
        );
        let round_tripped = lock.to_toml_string().unwrap();
        assert_eq!(round_tripped.matches("\"providers.v1\" =").count(), 1);
        assert!(!round_tripped.contains("discovery_sha256"));
        assert_eq!(
            LockFile::from_toml_str(&round_tripped, Path::new("carina-providers.lock"))
                .map(|lock| lock.to_toml_string().unwrap())
                .unwrap(),
            round_tripped,
            "the host table must serialize deterministically"
        );
    }

    #[test]
    fn unconsumed_discovery_pin_values_round_trip_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let serialized = format!(
            r#"version = {}

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = true

[registry_host."registry.carina-rs.dev".discovery_values]
"modules.v1" = "https://registry.carina-rs.dev/v1/modules/"
"providers.v1" = "https://registry.carina-rs.dev/v1/providers/"
"#,
            LockFile::CURRENT_VERSION
        );
        fs::write(&lock_path, serialized).unwrap();

        let lock = load_lock_file_for_test(&lock_path)
            .expect("a values-map host pin must load")
            .expect("the lock fixture must exist");
        lock.save(&lock_path).unwrap();
        let saved = fs::read_to_string(&lock_path).unwrap();

        assert!(
            saved.contains("\"modules.v1\" = \"https://registry.carina-rs.dev/v1/modules/\""),
            "{saved}"
        );
        assert_eq!(saved.matches("\"modules.v1\" =").count(), 1, "{saved}");
        load_lock_file_for_test(&lock_path)
            .expect("the round-tripped lock must remain parseable")
            .expect("the round-tripped lock must remain present");
    }

    #[test]
    fn registry_discovery_pin_direct_deserialization_requires_providers_v1() {
        #[derive(Debug, Deserialize)]
        struct DirectPinFixture {
            #[serde(rename = "discovery_values")]
            _discovery_values: RegistryDiscoveryPin,
        }

        let error = toml::from_str::<DirectPinFixture>(
            r#"[discovery_values]
"modules.v1" = "https://registry.carina-rs.dev/v1/modules/"
"#,
        )
        .expect_err("RegistryDiscoveryPin itself must reject a missing providers.v1 value");

        assert!(error.to_string().contains("providers.v1"), "{error}");
    }

    #[test]
    fn registry_discovery_pin_direct_deserialization_rejects_invalid_api_base_shape() {
        for api_base_url in ["http://evil.test/", "#fragment", "?query=only"] {
            let serialized = format!(r#""providers.v1" = "{api_base_url}""#);
            let error = toml::from_str::<RegistryDiscoveryPin>(&serialized)
                .expect_err("a persisted providers.v1 value must be an absolute HTTPS URL");

            assert!(error.to_string().contains("absolute HTTPS URL"), "{error}");
        }
    }

    #[test]
    fn unconsumed_discovery_values_cannot_carry_providers_v1() {
        let error = UnconsumedDiscoveryValues::try_from_values(BTreeMap::from([(
            PROVIDERS_V1_DISCOVERY_FIELD.into(),
            "https://registry.carina-rs.dev/v1/providers/".into(),
        )]))
        .expect_err("the retained-values type must reject consumed discovery material");

        assert!(error.to_string().contains("providers.v1"), "{error}");
    }

    #[test]
    fn registry_host_lock_error_preserves_invalid_discovery_pin_once() {
        let error = RegistryHostLockError::InvalidDiscoveryPin(
            RegistryDiscoveryPinError::MissingProvidersV1,
        );
        assert!(matches!(
            &error,
            RegistryHostLockError::InvalidDiscoveryPin(
                RegistryDiscoveryPinError::MissingProvidersV1
            )
        ));
        let rendered = error.to_string();
        assert_eq!(
            rendered
                .matches("registry discovery values are missing required providers.v1")
                .count(),
            1,
            "{rendered}"
        );
        assert!(std::error::Error::source(&error).is_none());
    }

    #[test]
    fn discovery_pin_comparison_ignores_retained_unconsumed_values() {
        let locked = discovery_pin_with_unconsumed_values(
            "https://registry.carina-rs.dev/v1/providers/",
            [("modules.v1", "https://registry.carina-rs.dev/v1/modules/")],
        );
        let resolved = discovery_pin_with_unconsumed_values(
            "https://registry.carina-rs.dev/v1/providers/",
            [("modules.v1", "https://registry.carina-rs.dev/v2/modules/")],
        );

        assert!(same_consumed_discovery_values(&locked, &resolved));
    }

    #[test]
    fn mutating_one_host_pin_is_observed_by_every_provider_for_that_host() {
        let hostname = "registry.carina-rs.dev";
        let mut lock = LockFile::default();
        lock.registry_host.insert(
            hostname.into(),
            RegistryHostLock::pinned(discovery_pin(
                "https://registry.carina-rs.dev/v1/providers/",
            )),
        );
        let providers = [
            ("aws", "carina-rs/aws", "0.5.0", "aws-shasum"),
            ("random", "carina-rs/random", "1.0.0", "random-shasum"),
        ];
        lock.provider = providers
            .iter()
            .copied()
            .map(|(name, source, version, sha256)| LockEntry {
                name: name.into(),
                kind: LockEntryKind::Version {
                    source: registry_source(source),
                    version: version.into(),
                    constraint: None,
                },
                sha256: sha256.into(),
                registry: Some(RegistryLock {
                    resolved_hostname: hostname.into(),
                    sequence: RegistrySequence::Absent,
                    sequence_anchor: RegistrySequenceAnchor::Unestablished,
                    valid_until_present: false,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: RegistrySignatureProtection::NotRequired,
                    transparency_log_present: false,
                }),
            })
            .collect();
        let resolved = resolved_registry(hostname, "https://registry.carina-rs.dev/v1/providers/");
        let dir = tempfile::tempdir().unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
        )
        .unwrap();
        let mut lock = install_lock.guard_lock_file_for_test(lock);

        assert_eq!(lock.registry_host.len(), 1);
        for (_, source, version, shasum) in providers {
            let source = registry_source(source);
            let source_key = RemoteSource::Registry(source.clone()).source_key();
            let mut persistent = PersistentLockFile::new(&mut lock);
            verify_registry_lock_pin(
                &mut persistent,
                ResolvedPublishedArtifact {
                    source_key: &source_key,
                    version,
                    shasum,
                    intent: PublishedVersionIntent::Version,
                },
                &resolved,
                None,
                true,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "the original host pin must verify for {}: {error}",
                    source.source_key()
                )
            });
        }

        let host_lock = lock
            .registry_host
            .get_mut(hostname)
            .expect("the shared host pin must still exist");
        let RegistryDiscoveryPinState::Pinned(pin) = &mut host_lock.discovery else {
            panic!("the shared host pin must still be pinned");
        };
        pin.api_base_url = "https://EVIL.example.com/v1/providers/".into();

        for (_, source, _, _) in providers {
            let source = registry_source(source);
            let error = match super::resolve_registry(
                &source,
                lock.registry_host.get(hostname),
                &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
                &FakeRegistryHttp::default().json(
                    "https://registry.carina-rs.dev/.well-known/carina.json",
                    r#"{"providers.v1":"/v1/providers/"}"#,
                ),
            ) {
                Ok(_) => panic!("the one mutated host pin must reject every referencing provider"),
                Err(error) => error,
            };

            assert!(
                error.contains(
                    "registry pinned discovery values mismatch for host registry.carina-rs.dev"
                ),
                "{error}"
            );
            assert!(
                error.contains(&format!(
                    "`carina providers repin-discovery registry.carina-rs.dev {}`",
                    dir.path().display()
                )),
                "{error}"
            );
            assert!(!error.contains(source.source_key().as_str()), "{error}");
        }
    }

    #[test]
    fn hostname_mismatch_does_not_report_the_discovery_repin_operation() {
        let lock = lock_with_registry_security_state_for_host(
            "old.registry.example",
            RegistrySignatureProtection::NotRequired,
        );
        let source = registry_source("carina-rs/aws");
        let source_key = RemoteSource::Registry(source.clone()).source_key();
        let resolved = resolved_registry(
            "registry.carina-rs.dev",
            "https://registry.carina-rs.dev/v1/providers/",
        );
        let dir = tempfile::tempdir().unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
        )
        .unwrap();
        let mut lock = install_lock.guard_lock_file_for_test(lock);
        let mut persistent = PersistentLockFile::new(&mut lock);
        let error = match verify_registry_lock_pin(
            &mut persistent,
            ResolvedPublishedArtifact {
                source_key: &source_key,
                version: "0.5.0",
                shasum: "pinned-shasum",
                intent: PublishedVersionIntent::Version,
            },
            &resolved,
            None,
            false,
        ) {
            Ok(_) => panic!("a provider hostname pin must reject a changed resolved hostname"),
            Err(error) => error,
        };
        assert!(error.contains("registry hostname pin mismatch"), "{error}");
        assert!(
            error.contains("lock has old.registry.example, resolved registry.carina-rs.dev"),
            "{error}"
        );
        assert!(
            !error.contains("carina providers repin-discovery"),
            "{error}"
        );
    }

    #[test]
    fn discovery_values_mismatch_reports_the_host_and_repin_operation() {
        let project_dir = tempfile::tempdir().unwrap();
        let source = registry_source("carina-rs/aws");
        let locked_pin = discovery_pin_with_unconsumed_values(
            "https://registry.carina-rs.dev/v1/providers/",
            [("modules.v1", "opaque-retained-value-from-a-newer-client")],
        );
        let locked_host = RegistryHostLock::pinned(locked_pin);
        let http = FakeRegistryHttp::default().json(
            "https://registry.carina-rs.dev/.well-known/carina.json",
            r#"{"providers.v1":"/v2/providers/"}"#,
        );
        let error = super::resolve_registry(
            &source,
            Some(&locked_host),
            &carina_core::paths::ResolvedPath::new(project_dir.path()).unwrap(),
            &http,
        )
        .expect_err("changed pinned discovery values must trip the host pin");

        assert!(
            error.contains(
                "registry pinned discovery values mismatch for host registry.carina-rs.dev"
            ),
            "{error}"
        );
        assert!(
            error.contains(
                "pinned providers.v1 was https://registry.carina-rs.dev/v1/providers/; resolved providers.v1 is https://registry.carina-rs.dev/v2/providers/"
            ),
            "{error}"
        );
        assert!(
            error.contains(&format!(
                "`carina providers repin-discovery registry.carina-rs.dev {}`",
                project_dir.path().display()
            )),
            "{error}"
        );
        assert!(
            error.contains("change to the pinned discovery values"),
            "{error}"
        );
        assert!(
            !error.contains("discarding this host's legacy discovery values"),
            "{error}"
        );
        assert!(
            !error.contains("opaque-retained-value-from-a-newer-client"),
            "{error}"
        );
        assert!(!error.contains("carina-rs/aws"), "{error}");
    }

    #[test]
    fn lock_load_rejects_unversioned_infra_lock_with_typed_remediation() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        fs::write(
            &lock_path,
            r#"[[provider]]
name = "awscc"
source = "github.com/carina-rs/carina-provider-awscc"
mode = "revision"
revision = "main"
resolved_sha = "967e645a7153522ca60ef942183d3fc338fc7c27"
sha256 = "3bd19254ba60717dabdc12c663ef96e0be72e5a2fbc192cf3a5d15ef6578f14f"
"#,
        )
        .unwrap();

        let error = load_lock_file_for_test(&lock_path).unwrap_err();
        assert!(matches!(
            &error,
            LockFileError::MissingVersion { path } if path == &lock_path
        ));
        let rendered = error.to_string();
        assert!(
            rendered.contains("predates lock format versioning"),
            "{rendered}"
        );
        assert!(
            rendered.contains("protection fields were stripped"),
            "{rendered}"
        );
        assert!(
            rendered.contains("restore this file from version control or backup"),
            "{rendered}"
        );
        assert!(
            rendered.contains("preserve it for manual inspection"),
            "{rendered}"
        );
        assert!(
            !rendered.to_ascii_lowercase().contains("delete"),
            "{rendered}"
        );
    }

    #[test]
    fn lock_load_keeps_malformed_toml_as_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        fs::write(&lock_path, "version = [\n").unwrap();

        let error = load_lock_file_for_test(&lock_path).unwrap_err();
        assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
        let rendered = error.to_string();
        assert!(
            rendered.contains("correct the reported malformed record in place"),
            "{rendered}"
        );
        assert!(
            rendered.contains("preserving every other provider and registry protection record"),
            "{rendered}"
        );
    }

    #[test]
    fn resolve_all_string_boundary_preserves_lock_parse_source() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("carina-providers.lock"), "version = [\n").unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
        )
        .unwrap();

        let rendered = resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(&[]),
            LockMode::Normal,
        )
        .expect_err("a malformed lock must fail before provider resolution")
        .to_string();

        assert!(rendered.contains("Failed to parse"), "{rendered}");
        assert!(
            rendered.contains("line 1") && rendered.contains("column"),
            "the string boundary dropped the typed TOML parse source: {rendered}"
        );
    }

    #[test]
    fn identity_pin_conflict_error_names_the_offending_provider_records() {
        let error = LockFile::from_toml_str(
            r#"version = 6

[unpinned_registry_ratchets."carina-rs/aws"]
sequence_present = false
valid_until_present = false
signature_state = "required_current"
source_oidc_issuer = "issuer-a"
source_repository_owner_id = "owner"
source_repository_id = "identity-a"
stable_workflow = "release.yml"
transparency_log_present = false

[unpinned_registry_ratchets."registry.carina-rs.dev/carina-rs/aws"]
sequence_present = false
valid_until_present = false
signature_state = "required_current"
source_oidc_issuer = "issuer-b"
source_repository_owner_id = "owner"
source_repository_id = "identity-b"
stable_workflow = "release.yml"
transparency_log_present = false
"#,
            Path::new("carina-providers.lock"),
        )
        .expect_err("canonical duplicate records with different pins must conflict");

        assert!(
            matches!(error, LockFileError::RegistryIdentityPinConflict { .. }),
            "{error}"
        );
        let rendered = error.to_string();
        assert!(rendered.contains("carina-rs/aws"), "{rendered}");
        assert!(
            rendered.contains("correct those provider records in place"),
            "{rendered}"
        );
        assert!(
            rendered.contains("preserving all other provider and registry protection records"),
            "{rendered}"
        );
    }

    #[test]
    fn lock_file_error_messages_never_instruct_wholesale_deletion() {
        let mut errors = LockFileError::display_test_samples();
        errors.extend([4, 5].map(|found| {
            (
                "UnsupportedVersion",
                LockFileError::UnsupportedVersion {
                    path: PathBuf::from("project/carina-providers.lock"),
                    project_dir: PathBuf::from("project"),
                    found,
                    supported: LockFile::CURRENT_VERSION,
                },
            )
        }));

        let forbidden = [
            "delete",
            "remove the lock file",
            "remove this lock file",
            "discard the lock file",
            "discard this lock file",
            "erase the lock file",
            "unlink the lock file",
        ];
        let mut violations = Vec::new();
        for (variant, error) in &errors {
            let mut rendered = error.to_string().to_ascii_lowercase();
            if let LockFileError::UnsupportedVersion {
                found: 5,
                project_dir,
                ..
            } = error
            {
                let init = ProjectCommand::new("init", project_dir);
                let allowed_deletion =
                    "if the file contains nothing but its `version` line, delete it";
                let conditional = format!(
                    "in that case, {allowed_deletion}; `{init}` writes a new one once the project declares a provider to install."
                )
                .to_ascii_lowercase();
                assert!(rendered.contains(&conditional), "{rendered}");
                assert_eq!(rendered.matches(allowed_deletion).count(), 1, "{rendered}");
                // Exempt only this bounded clause; scan all remaining text below.
                rendered = rendered.replacen(allowed_deletion, "", 1);
            }
            for phrase in forbidden {
                if rendered.contains(phrase) {
                    violations.push(format!("{variant} contains {phrase:?}: {rendered}"));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "lock errors must direct bounded repair instead of wholesale deletion:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn lock_load_accepts_signature_required_while_awaiting_identity_pin() {
        let stripped = fully_protected_lock_toml()
            .lines()
            .filter(|line| {
                !line.starts_with("source_")
                    && !line.starts_with("stable_workflow")
                    && !line.starts_with("prerelease_workflow")
            })
            .map(|line| {
                if line == "signature_state = \"required_current\"" {
                    "signature_state = \"required_unpinned\""
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let lock = LockFile::from_toml_str(&stripped, Path::new("carina-providers.lock"))
            .expect("required-but-unpinned signature state must be representable");
        assert_eq!(
            lock.known_registry_ratchets("carina-rs/aws")
                .unwrap()
                .signature,
            RegistrySignatureProtection::Required(SignerPinState::Unpinned)
        );
    }

    #[test]
    fn lock_load_rejects_identity_when_signature_is_not_required() {
        let contradictory = fully_protected_lock_toml().replace(
            "signature_state = \"required_current\"\n",
            "signature_state = \"not_required\"\n",
        );
        assert_lock_toml_is_rejected(&contradictory);
    }

    #[test]
    fn lock_load_rejects_partial_signature_identity_pin() {
        let contradictory = fully_protected_lock_toml()
            .lines()
            .filter(|line| !line.starts_with("source_oidc_issuer"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_lock_toml_is_rejected(&contradictory);
    }

    #[test]
    fn v5_lock_load_rejects_misspelled_signer_field() {
        let misspelled = fully_protected_lock_toml().replace(
            "transparency_log_present = true\n",
            "stable_workflw = \"release.yml\"\ntransparency_log_present = true\n",
        );

        let error = LockFile::from_toml_str(&misspelled, Path::new("carina-providers.lock"))
            .expect_err("unknown signer fields must not silently become absent pins");

        assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
        assert!(error.to_string().contains("stable_workflw"), "{error}");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn v5_unpinned_registry_ratchet_rejects_misspelled_signer_field() {
        let misspelled = r#"version = 6

[unpinned_registry_ratchets."carina-rs/aws"]
sequence_present = false
valid_until_present = false
signature_state = "required_unpinned"
stable_workflw = "release.yml"
transparency_log_present = false
"#;

        let error = LockFile::from_toml_str(misspelled, Path::new("carina-providers.lock"))
            .expect_err("unknown unpinned-ratchet signer fields must be rejected");

        assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
        assert!(error.to_string().contains("stable_workflw"), "{error}");
        assert!(error.to_string().contains("unknown field"), "{error}");
    }

    #[test]
    fn lock_load_rejects_stripped_signature_presence() {
        let stripped =
            fully_protected_lock_toml().replace("signature_state = \"required_current\"\n", "");
        assert_lock_toml_is_rejected(&stripped);
    }

    #[test]
    fn lock_load_rejects_stripped_sequence_protection() {
        for stripped in [
            fully_protected_lock_toml().replace("sequence = 7\n", ""),
            fully_protected_lock_toml().replace("sequence_present = true\n", ""),
            fully_protected_lock_toml().replace("sequence_anchor_established = true\n", ""),
            fully_protected_lock_toml().replace("sequence_anchor = 7\n", ""),
            fully_protected_lock_toml().replace("sequence_anchor = 7\n", "sequence_anchor = 8\n"),
        ] {
            assert_lock_toml_is_rejected(&stripped);
        }
    }

    #[test]
    fn lock_load_rejects_reset_pending_with_an_established_anchor() {
        let reset_pending = reset_pending_lock_toml();
        assert!(
            reset_pending.contains("sequence_anchor_reset_pending = true"),
            "{reset_pending}"
        );

        for inconsistent in [
            reset_pending.replace(
                "sequence_anchor_reset_pending = true\n",
                "sequence_anchor_reset_pending = true\nsequence_anchor = 7\n",
            ),
            reset_pending.replace(
                "sequence_anchor_established = false\n",
                "sequence_anchor_established = true\nsequence_anchor = 7\n",
            ),
        ] {
            assert_lock_toml_is_rejected(&inconsistent);
        }
    }

    #[test]
    fn lock_load_rejects_stripped_transparency_log_presence() {
        let stripped = fully_protected_lock_toml().replace("transparency_log_present = true\n", "");
        assert_lock_toml_is_rejected(&stripped);
    }

    #[test]
    fn registry_host_discovery_pin_is_all_or_nothing_on_load() {
        let pinned = fully_protected_lock_toml();
        for inconsistent in [
            pinned.replace(
                "\n[registry_host.\"registry.carina-rs.dev\".discovery_values]\n\"providers.v1\" = \"https://registry.carina-rs.dev/v1/providers/\"\n",
                "",
            ),
            pinned.replace(
                "\"providers.v1\" = \"https://registry.carina-rs.dev/v1/providers/\"\n",
                "",
            ),
            pinned.replace("discovery_pin_present = true\n", ""),
            pinned.replace(
                "discovery_pin_present = true\n",
                "discovery_pin_present = false\n",
            ),
        ] {
            assert_lock_toml_is_rejected(&inconsistent);
        }
    }

    #[test]
    fn registry_host_load_rejects_unpinned_state_carrying_providers_v1() {
        let inconsistent = fully_protected_lock_toml().replace(
            "discovery_pin_present = true\n",
            "discovery_pin_present = false\n",
        );

        let error = LockFile::from_toml_str(&inconsistent, Path::new("carina-providers.lock"))
            .expect_err("an unpinned host must not retain the consumed providers.v1 value");

        assert!(error.to_string().contains("providers.v1"), "{error}");
    }

    #[test]
    fn existing_registry_locks_default_sticky_yanked_set_to_empty() {
        let serialized = fully_protected_lock_toml();
        assert!(serialized.starts_with("version = 6\n"), "{serialized}");
        assert!(!serialized.contains("yanked_versions"), "{serialized}");

        let lock =
            LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock")).unwrap();
        let registry = lock.provider[0].registry.as_ref().unwrap();
        assert!(registry.yanked_versions().is_empty());
        assert!(
            lock.to_toml_string().unwrap().starts_with("version = 6\n"),
            "the defaulted yank set must remain stable within lock format v6"
        );
    }

    #[test]
    fn registry_identity_pin_toml_roundtrip_preserves_flat_bytes() {
        let lock = LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: registry_host_table(
                "registry.carina-rs.dev",
                "https://registry.carina-rs.dev/v1/providers/",
            ),
            provider: vec![LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source("carina-rs/aws"),
                    version: "0.5.0".into(),
                    constraint: None,
                },
                sha256: "abc".into(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: signed_fixture_pin(),
                    transparency_log_present: false,
                }),
            }],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        };
        let expected = format!(
            r#"version = 6

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = true

[registry_host."registry.carina-rs.dev".discovery_values]
"providers.v1" = "https://registry.carina-rs.dev/v1/providers/"

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "version"
version = "0.5.0"
sha256 = "abc"

[provider.registry]
resolved_hostname = "registry.carina-rs.dev"
sequence_present = true
sequence = 7
sequence_anchor_established = true
sequence_anchor = 7
valid_until_present = true
signature_state = "required_current"
source_oidc_issuer = {SIGNED_FIXTURE_ISSUER:?}
source_repository_owner_id = "131804563"
source_repository_id = "632596897"
prerelease_workflow = {SIGNED_FIXTURE_WORKFLOW:?}
transparency_log_present = false
"#
        );

        let serialized = lock.to_toml_string().unwrap();
        assert_eq!(serialized, expected);
        let reparsed =
            LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock")).unwrap();
        assert_eq!(reparsed.to_toml_string().unwrap(), expected);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("carina-providers.lock");
        reparsed.save(&path).unwrap();
        let saved = fs::read(path).unwrap();
        assert_eq!(saved.as_slice(), expected.as_bytes());
    }

    #[test]
    fn registry_signature_states_roundtrip_through_lock_and_ratchet_serializers() {
        let source = SourcePin {
            oidc_issuer: "issuer-a".into(),
            repository_owner_id: "owner-a".into(),
            repository_id: "repo-a".into(),
        };
        let states = vec![
            RegistrySignatureProtection::NotRequired,
            RegistrySignatureProtection::Required(SignerPinState::Unpinned),
            signature_pin("identity-a", "issuer-a"),
            RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
                source: source.clone(),
                workflows: WorkflowPins::Stable(WorkflowPin("stable.yml".into())),
            })),
            RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
                source: source.clone(),
                workflows: WorkflowPins::Prerelease(WorkflowPin("ci.yml".into())),
            })),
            RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
                source,
                workflows: WorkflowPins::Both {
                    stable: WorkflowPin("stable.yml".into()),
                    prerelease: WorkflowPin("ci.yml".into()),
                },
            })),
        ];

        for signature in states {
            let lock = lock_with_registry_security_state(signature.clone());
            let serialized_lock = lock.to_toml_string().unwrap();
            let reparsed_lock =
                LockFile::from_toml_str(&serialized_lock, Path::new("carina-providers.lock"))
                    .unwrap();
            assert_eq!(
                reparsed_lock
                    .known_registry_ratchets("carina-rs/aws")
                    .unwrap()
                    .signature,
                signature
            );

            let ratchets = RegistryRatchets {
                signature: signature.clone(),
                ..RegistryRatchets::default()
            };
            let serialized_ratchets = toml::to_string(&ratchets).unwrap();
            let reparsed_ratchets: RegistryRatchets = toml::from_str(&serialized_ratchets).unwrap();
            assert_eq!(reparsed_ratchets.signature, signature);
        }
    }

    #[test]
    fn registry_ratchet_serializer_rejects_contradictory_signature_encodings() {
        let source_without_workflow = RegistryRatchetsSerde {
            sequence_present: false,
            sequence: None,
            valid_until_present: false,
            yanked_versions: BTreeSet::new(),
            signature_state: RegistrySignatureStateSerde::RequiredCurrent,
            source_oidc_issuer: Some("issuer-a".into()),
            source_repository_owner_id: Some("owner-a".into()),
            source_repository_id: Some("repo-a".into()),
            stable_workflow: None,
            prerelease_workflow: None,
            transparency_log_present: false,
        };
        assert!(matches!(
            RegistryRatchets::try_from(source_without_workflow),
            Err(RegistryLockError::InconsistentSignature)
        ));

        let unpinned_with_current = RegistryRatchetsSerde {
            sequence_present: false,
            sequence: None,
            valid_until_present: false,
            yanked_versions: BTreeSet::new(),
            signature_state: RegistrySignatureStateSerde::RequiredUnpinned,
            source_oidc_issuer: Some("issuer-a".into()),
            source_repository_owner_id: Some("owner-a".into()),
            source_repository_id: Some("repo-a".into()),
            stable_workflow: Some("release.yml".into()),
            prerelease_workflow: None,
            transparency_log_present: false,
        };
        assert!(matches!(
            RegistryRatchets::try_from(unpinned_with_current),
            Err(RegistryLockError::InconsistentSignature)
        ));
    }

    #[test]
    fn registry_ratchet_serializer_rejects_sequence_anchor_encodings() {
        for inconsistent in [
            r#"sequence_present = false
sequence_anchor_established = false
valid_until_present = false
signature_state = "not_required"
transparency_log_present = false
"#,
            r#"sequence_present = false
sequence_anchor_reset_pending = true
valid_until_present = false
signature_state = "not_required"
transparency_log_present = false
"#,
        ] {
            let error = toml::from_str::<RegistryRatchets>(inconsistent)
                .expect_err("unpinned observations must reject every anchor field");
            assert!(error.to_string().contains("unknown field"), "{error}");
        }
    }

    #[test]
    fn lock_load_rejects_sequence_anchor_fields_on_unpinned_ratchets() {
        let encoded = toml::to_string(&RegistryRatchets::default()).unwrap();
        assert!(!encoded.contains("sequence_anchor"), "{encoded}");

        let version = LockFile::CURRENT_VERSION;
        for anchor_fields in [
            "sequence_anchor_established = false\n",
            "sequence_anchor_reset_pending = true\n",
            "sequence_anchor_established = true\nsequence_anchor = 7\n",
        ] {
            let serialized = format!(
                r#"version = {version}

[unpinned_registry_ratchets."carina-rs/aws"]
sequence_present = false
{anchor_fields}valid_until_present = false
signature_state = "not_required"
transparency_log_present = false
"#
            );
            let error = LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock"))
                .expect_err("unpinned observations must not accept sequence-anchor state");

            assert!(matches!(error, LockFileError::Parse { .. }), "{error}");
            assert!(error.to_string().contains("unknown field"), "{error}");
        }
    }

    #[test]
    fn registry_signature_merge_retains_requirement_and_any_existing_pin() {
        let awaiting = RegistryRatchets {
            signature: RegistrySignatureProtection::Required(SignerPinState::Unpinned),
            ..RegistryRatchets::default()
        };
        let pinned = RegistryRatchets {
            signature: signature_pin("identity-a", "issuer-a"),
            ..RegistryRatchets::default()
        };

        assert_eq!(
            RegistryRatchets::default()
                .merge(&awaiting)
                .unwrap()
                .signature,
            RegistrySignatureProtection::Required(SignerPinState::Unpinned)
        );
        assert_eq!(
            awaiting.clone().merge(&pinned).unwrap().signature,
            signature_pin("identity-a", "issuer-a")
        );
        assert_eq!(
            pinned.merge(&awaiting).unwrap().signature,
            signature_pin("identity-a", "issuer-a")
        );
    }

    #[test]
    fn normal_registry_ratchet_storage_cannot_lower_signature_requirement() {
        let source = "carina-rs/aws";
        let downgrade = RegistryRatchets::default();

        let mut pinned = lock_with_registry_security_state(RegistrySignatureProtection::Required(
            SignerPinState::Unpinned,
        ));
        pinned
            .store_registry_ratchets(source, downgrade.clone())
            .unwrap();
        assert!(
            pinned.provider[0]
                .registry
                .as_ref()
                .unwrap()
                .signature
                .is_required()
        );

        let mut unpinned = LockFile::default();
        unpinned
            .store_registry_ratchets(
                source,
                RegistryRatchets {
                    signature: RegistrySignatureProtection::Required(SignerPinState::Unpinned),
                    ..RegistryRatchets::default()
                },
            )
            .unwrap();
        unpinned.store_registry_ratchets(source, downgrade).unwrap();
        assert!(
            unpinned
                .known_registry_ratchets(source)
                .unwrap()
                .signature
                .is_required()
        );
    }

    #[test]
    fn rebootstrap_uses_one_duplicate_entry_for_preview_and_commit() {
        let mut lock = lock_with_duplicate_registry_source(signature_pin("identity-a", "issuer-a"));
        let before = lock.provider[1].registry.as_ref().unwrap().clone();

        let recovery = lock.prepare_registry_rebootstrap("carina-rs/aws").unwrap();
        let preview = recovery.freshness();
        assert_eq!(preview.sequence, before.sequence.value());
        assert_eq!(preview.sequence_anchor, before.sequence_anchor.value());
        recovery.commit().unwrap();

        assert!(lock.provider[0].registry.is_none());
        let after = lock.provider[1].registry.as_ref().unwrap();
        assert_eq!(after.sequence, RegistrySequence::Absent);
        assert_eq!(after.sequence_anchor, RegistrySequenceAnchor::ResetPending);
        assert_eq!(after.yanked_versions, before.yanked_versions);
        assert_eq!(after.signature, before.signature);
        assert_eq!(after.valid_until_present, before.valid_until_present);
        assert_eq!(
            after.transparency_log_present,
            before.transparency_log_present
        );
    }

    #[test]
    fn repin_identity_uses_one_duplicate_entry_for_preview_and_commit() {
        let mut lock = lock_with_duplicate_registry_source(signature_pin("identity-a", "issuer-a"));
        let before = lock.provider[1].registry.as_ref().unwrap().clone();

        let recovery = lock
            .prepare_registry_identity_repin("carina-rs/aws")
            .unwrap();
        let RegistrySignatureProtection::Required(SignerPinState::Current(before_pin)) =
            &before.signature
        else {
            panic!("fixture must carry a current signer pin");
        };
        assert_eq!(recovery.identity_pin(), &before_pin.clone());
        recovery.commit().unwrap();

        assert!(lock.provider[0].registry.is_none());
        let after = lock.provider[1].registry.as_ref().unwrap();
        assert_eq!(
            after.signature,
            RegistrySignatureProtection::Required(SignerPinState::Unpinned)
        );
        assert_eq!(after.sequence, before.sequence);
        assert_eq!(after.sequence_anchor, before.sequence_anchor);
        assert_eq!(after.yanked_versions, before.yanked_versions);
        assert_eq!(after.valid_until_present, before.valid_until_present);
        assert_eq!(
            after.transparency_log_present,
            before.transparency_log_present
        );
    }

    #[test]
    fn repin_identity_clears_the_source_and_both_channel_workflows_together() {
        let pins = CurrentSignerPins {
            source: SourcePin {
                oidc_issuer: "issuer-a".into(),
                repository_owner_id: "owner-a".into(),
                repository_id: "repo-a".into(),
            },
            workflows: WorkflowPins::Both {
                stable: WorkflowPin("release.yml".into()),
                prerelease: WorkflowPin("ci.yml".into()),
            },
        };
        let mut lock = lock_with_registry_security_state(RegistrySignatureProtection::Required(
            SignerPinState::Current(pins.clone()),
        ));
        let before = lock.provider[0].registry.as_ref().unwrap().clone();

        let recovery = lock
            .prepare_registry_identity_repin("carina-rs/aws")
            .unwrap();
        assert_eq!(recovery.identity_pin(), &pins);
        recovery.commit().unwrap();

        let after = lock.provider[0].registry.as_ref().unwrap();
        assert_eq!(
            after.signature,
            RegistrySignatureProtection::Required(SignerPinState::Unpinned)
        );
        assert_eq!(after.sequence, before.sequence);
        assert_eq!(after.sequence_anchor, before.sequence_anchor);
        assert_eq!(after.yanked_versions, before.yanked_versions);
        assert_eq!(after.valid_until_present, before.valid_until_present);
        assert_eq!(
            after.transparency_log_present,
            before.transparency_log_present
        );
    }

    #[test]
    fn repin_identity_preserves_yank_and_all_other_registry_ratchets() {
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        let before_entry = lock.find_by_source("carina-rs/aws").unwrap().clone();

        let recovery = lock
            .prepare_registry_identity_repin("registry.carina-rs.dev/carina-rs/aws")
            .unwrap();
        let preview = recovery.identity_pin().clone();
        assert_eq!(
            preview,
            CurrentSignerPins {
                source: SourcePin {
                    oidc_issuer: "issuer-a".into(),
                    repository_owner_id: "owner".into(),
                    repository_id: "identity-a".into(),
                },
                workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
            }
        );
        recovery.commit().unwrap();

        let ratchets = lock.known_registry_ratchets("carina-rs/aws").unwrap();
        assert_known_yank_is_still_refused(&lock);
        assert_eq!(ratchets.sequence, RegistrySequence::Present(7));
        assert!(ratchets.valid_until_present);
        assert!(ratchets.transparency_log_present);
        assert_eq!(
            ratchets.signature,
            RegistrySignatureProtection::Required(SignerPinState::Unpinned)
        );
        assert_eq!(
            lock.registry_sequence_anchor("carina-rs/aws"),
            Some(RegistrySequenceAnchor::Established(5))
        );
        let after_entry = lock.find_by_source("carina-rs/aws").unwrap();
        assert_eq!(after_entry.sha256, before_entry.sha256);
        assert_eq!(after_entry.kind, before_entry.kind);
    }

    #[test]
    fn prepared_discovery_repin_preview_is_total_by_construction() {
        let mut lock = lock_with_registry_security_state(RegistrySignatureProtection::NotRequired);
        let prepared = lock
            .prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap();

        // This in-module assertion pins the structural guarantee directly:
        // every prepared value carries one non-optional, exhaustively tagged
        // discard target, including the migration-pending case.
        assert!(matches!(
            &prepared.discarded,
            PreparedRegistryDiscoveryRepinState::Pinned { discarded, .. }
                if discarded == &discovery_pin("https://registry.carina-rs.dev/v1/providers/")
        ));
        assert!(
            prepared
                .to_string()
                .contains("Discarding pinned discovery value providers.v1")
        );
    }

    #[test]
    fn migrated_discovery_repin_commit_is_the_authorization_transition() {
        let loaded = LockFile::parse_toml_str(
            pending_discovery_lock_toml(),
            Path::new("carina-providers.lock"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
        .unwrap();
        let mut lock = loaded;
        let prepared = lock
            .prepare_registry_discovery_repin("Registry.Carina-RS.dev")
            .expect("the bounded recovery must remain reachable after migration");
        assert!(matches!(
            &prepared.discarded,
            PreparedRegistryDiscoveryRepinState::MigrationPending(pins)
                if pins.len() == 1
                    && pins.iter().any(|pin| pin.discovery_sha256 == "legacy-discovery-sha256")
        ));
        let preview = prepared.to_string();
        assert!(
            preview.contains("Discarding migrated legacy discovery API base"),
            "{preview}"
        );
        assert!(
            preview.contains("Discarding migrated legacy discovery document SHA-256"),
            "{preview}"
        );
        drop(prepared);
        assert!(matches!(
            lock.registry_host
                .get("registry.carina-rs.dev")
                .map(|host| &host.discovery),
            Some(RegistryDiscoveryPinState::MigrationPendingAuthorization(_))
        ));

        lock.prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap()
            .commit();
        assert!(matches!(
            lock.registry_host
                .get("registry.carina-rs.dev")
                .map(|host| &host.discovery),
            Some(RegistryDiscoveryPinState::Unpinned(additional)) if additional.is_empty()
        ));
    }

    #[test]
    fn migrated_discovery_repin_without_load_context_uses_generic_wording() {
        let mut lock = LockFile::from_toml_str(
            pending_discovery_lock_toml(),
            Path::new("carina-providers.lock"),
        )
        .unwrap();

        let prepared = lock
            .prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap();
        let preview = prepared.to_string();

        assert!(
            preview.contains("Discarding migrated legacy discovery API base"),
            "{preview}"
        );
        assert!(
            preview.contains("Discarding migrated legacy discovery document SHA-256"),
            "{preview}"
        );
        assert!(
            !preview.contains("Provider lock format migration"),
            "{preview}"
        );
    }

    #[test]
    fn discovery_repin_normalizes_mixed_case_host_argument() {
        let mut lock = lock_with_registry_security_state(RegistrySignatureProtection::NotRequired);

        lock.prepare_registry_discovery_repin("Registry.Carina-RS.dev")
            .unwrap()
            .commit();

        assert!(
            lock.registry_host
                .get("registry.carina-rs.dev")
                .unwrap()
                .pin_for_test()
                .is_none()
        );
    }

    #[test]
    fn discovery_repin_clears_consumed_host_values_and_preserves_every_provider_field() {
        let hostname = "registry.carina-rs.dev";
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        lock.provider.push(LockEntry {
            name: "random".into(),
            kind: LockEntryKind::Version {
                source: registry_source("carina-rs/random"),
                version: "1.0.0".into(),
                constraint: Some("^1".into()),
            },
            sha256: "random-shasum".into(),
            registry: Some(RegistryLock {
                resolved_hostname: hostname.into(),
                sequence: RegistrySequence::Present(11),
                sequence_anchor: RegistrySequenceAnchor::Established(9),
                valid_until_present: true,
                yanked_versions: YankedRegistryVersions(BTreeSet::from(["0.9.0".into()])),
                signature: signature_pin("identity-b", "issuer-b"),
                transparency_log_present: true,
            }),
        });
        lock.registry_host.insert(
            "registry.example.test".into(),
            registry_host_lock("https://registry.example.test/providers/"),
        );
        let providers_before = serde_json::to_value(&lock.provider).unwrap();
        let other_host_before = lock
            .registry_host
            .get("registry.example.test")
            .unwrap()
            .clone();

        let recovery = lock.prepare_registry_discovery_repin(hostname).unwrap();
        assert!(matches!(
            &recovery.discarded,
            PreparedRegistryDiscoveryRepinState::Pinned { discarded, .. }
                if discarded == &discovery_pin("https://registry.carina-rs.dev/v1/providers/")
        ));
        recovery.commit();

        assert!(
            lock.registry_host
                .get(hostname)
                .expect("the host record itself must survive")
                .pin_for_test()
                .is_none(),
            "the next verified discovery fetch must see first contact"
        );
        assert_eq!(
            lock.registry_host.get("registry.example.test"),
            Some(&other_host_before),
            "other hosts must not be changed"
        );
        assert_eq!(
            serde_json::to_value(&lock.provider).unwrap(),
            providers_before,
            "discovery recovery must not rewrite any provider field"
        );
        assert!(
            lock.provider[0]
                .registry
                .as_ref()
                .unwrap()
                .yanked_versions
                .contains("0.4.0")
        );
        assert!(
            lock.provider[1]
                .registry
                .as_ref()
                .unwrap()
                .yanked_versions
                .contains("0.9.0")
        );
    }

    #[test]
    fn discovery_repin_preserves_unconsumed_pinned_values() {
        let hostname = "registry.carina-rs.dev";
        let mut lock = lock_with_registry_security_state(RegistrySignatureProtection::NotRequired);
        let host = lock.registry_host.get_mut(hostname).unwrap();
        let RegistryDiscoveryPinState::Pinned(pin) = &mut host.discovery else {
            panic!("fixture host must begin pinned");
        };
        pin.additional = UnconsumedDiscoveryValues::try_from_values(BTreeMap::from([(
            "modules.v1".into(),
            "https://registry.carina-rs.dev/v1/modules/".into(),
        )]))
        .unwrap();

        lock.prepare_registry_discovery_repin(hostname)
            .unwrap()
            .commit();
        let serialized = lock.to_toml_string().unwrap();

        assert!(
            serialized.contains("\"modules.v1\" = \"https://registry.carina-rs.dev/v1/modules/\""),
            "{serialized}"
        );
        assert!(!serialized.contains("\"providers.v1\" ="), "{serialized}");
        assert!(
            serialized.contains("discovery_pin_present = false"),
            "{serialized}"
        );
        let reloaded =
            LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock")).unwrap();
        let reloaded_host = reloaded.registry_host.get(hostname).unwrap();
        assert!(
            reloaded_host.pin_for_test().is_none(),
            "retained unconsumed values must not re-arm the consumed API-base pin"
        );

        let source = registry_source("carina-rs/aws");
        let resolved = resolve_registry(
            &source,
            Some(reloaded_host),
            &FakeRegistryHttp::default().json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            ),
        )
        .expect("first contact must re-pin the consumed value");
        assert_eq!(
            resolved
                .discovery_pin
                .values()
                .find(|(field, _)| *field == "modules.v1")
                .map(|(_, value)| value),
            Some("https://registry.carina-rs.dev/v1/modules/")
        );
        assert_eq!(
            resolved.discovery_pin.api_base_url(),
            "https://registry.carina-rs.dev/v1/providers/"
        );
    }

    #[test]
    fn discovery_repin_supplies_no_replacement_and_round_trips_unpinned() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));

        let missing_error = match lock.prepare_registry_discovery_repin("missing.example.test") {
            Ok(_) => panic!("an unknown host must not produce a prepared recovery"),
            Err(error) => error,
        };
        assert_eq!(
            missing_error,
            RegistryLockRecoveryError::RegistryHostStateNotFound {
                host: "missing.example.test".into(),
            }
        );

        lock.prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap()
            .commit();
        lock.save(&lock_path).unwrap();
        let mut reloaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();

        assert!(
            reloaded
                .registry_host
                .get("registry.carina-rs.dev")
                .unwrap()
                .pin_for_test()
                .is_none()
        );
        let error = match reloaded.prepare_registry_discovery_repin("registry.carina-rs.dev") {
            Ok(_) => panic!("an already cleared host must not preview invented replacement values"),
            Err(error) => error,
        };
        assert_eq!(
            error,
            RegistryLockRecoveryError::DiscoveryAlreadyUnpinned {
                host: "registry.carina-rs.dev".into(),
            }
        );
        assert!(error.to_string().contains("awaiting a new discovery pin"));
    }

    #[test]
    fn repin_identity_retains_signature_requirement_and_refuses_unsigned_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        lock.prepare_registry_identity_repin("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        let source = registry_source("carina-rs/aws");
        let source_key = RemoteSource::Registry(source.clone()).source_key();
        let registry = resolved_registry(
            "registry.carina-rs.dev",
            "https://registry.carina-rs.dev/v1/providers/",
        );
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
        )
        .unwrap();
        let mut lock = install_lock.guard_lock_file_for_test(lock);
        let mut persistent = PersistentLockFile::new(&mut lock);

        let error = match verify_registry_lock_pin(
            &mut persistent,
            ResolvedPublishedArtifact {
                source_key: &source_key,
                version: "0.5.0",
                shasum: "pinned-shasum",
                intent: PublishedVersionIntent::Version,
            },
            &registry,
            None,
            true,
        ) {
            Ok(_) => panic!("repinning an identity must not permit an unsigned artifact"),
            Err(error) => error,
        };

        assert!(error.contains("signed to unsigned"), "{error}");
        assert!(
            error.contains("No sanctioned recovery operation clears this refusal."),
            "{error}"
        );
        assert!(
            !error.contains("carina providers repin-identity"),
            "{error}"
        );
    }

    #[test]
    fn rebootstrap_clears_freshness_together_and_preserves_other_security_state() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        let before_entry = lock.find_by_source("carina-rs/aws").unwrap().clone();

        let recovery = lock.prepare_registry_rebootstrap("carina-rs/aws").unwrap();
        let preview = recovery.freshness();
        assert_eq!(preview.sequence, Some(7));
        assert_eq!(preview.sequence_anchor, Some(5));
        recovery.commit().unwrap();

        let ratchets = lock.known_registry_ratchets("carina-rs/aws").unwrap();
        assert_eq!(ratchets.sequence, RegistrySequence::Absent);
        assert_known_yank_is_still_refused(&lock);
        assert_eq!(ratchets.signature, signature_pin("identity-a", "issuer-a"));
        assert!(ratchets.valid_until_present);
        assert!(ratchets.transparency_log_present);
        assert_eq!(
            lock.registry_sequence_anchor("carina-rs/aws"),
            Some(RegistrySequenceAnchor::ResetPending)
        );
        let after_entry = lock.find_by_source("carina-rs/aws").unwrap();
        assert_eq!(after_entry.sha256, before_entry.sha256);
        assert_eq!(after_entry.kind, before_entry.kind);

        lock.save(&lock_path).unwrap();
        let reloaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(
            reloaded.known_registry_ratchets("carina-rs/aws").unwrap(),
            ratchets
        );
        assert_eq!(
            reloaded.registry_sequence_anchor("carina-rs/aws"),
            Some(RegistrySequenceAnchor::ResetPending)
        );
    }

    #[test]
    fn rebootstrap_makes_missing_sequence_first_contact_instead_of_downgrade() {
        let source = registry_source("carina-rs/aws");
        let listing_without_sequence = RegistryVersions {
            sequence: None,
            valid_until: Some("2999-01-01T00:00:00Z".into()),
            versions: vec![RegistryVersion {
                version: "0.4.0".into(),
                yanked: true,
            }],
        };
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));

        let before = lock.known_registry_ratchets("carina-rs/aws").unwrap();
        let error = match ValidatedRegistryListing::validate(
            &source,
            &listing_without_sequence,
            &before,
            lock.registry_sequence_previous_state("carina-rs/aws"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        ) {
            Ok(_) => panic!("an established sequence anchor must reject a missing sequence"),
            Err(error) => error,
        };
        assert!(
            error.contains("registry sequence field disappeared"),
            "{error}"
        );
        assert!(
            error.contains("`carina providers re-bootstrap carina-rs/aws`"),
            "{error}"
        );

        lock.prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();

        let after = lock.known_registry_ratchets("carina-rs/aws").unwrap();
        assert_eq!(after.sequence, RegistrySequence::Absent);
        assert_eq!(
            lock.registry_sequence_anchor("carina-rs/aws"),
            Some(RegistrySequenceAnchor::ResetPending)
        );
        let validated = ValidatedRegistryListing::validate(
            &source,
            &listing_without_sequence,
            &after,
            lock.registry_sequence_previous_state("carina-rs/aws"),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
        .expect("re-bootstrap must make a sequence-less listing first contact");
        let (_, validated_sequence) = validated.into_parts();
        let (sequence_anchor, _) = validated_sequence.into_anchor_and_notice(&source.source_key());
        assert_eq!(sequence_anchor, RegistrySequenceAnchor::Unestablished);
    }

    #[test]
    fn rollback_with_dropped_yank_suppresses_incomplete_rebootstrap_advice() {
        let source = registry_source("carina-rs/aws");
        let lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        let locked = lock.known_registry_ratchets("carina-rs/aws").unwrap();
        let previous_sequence_state = lock.registry_sequence_previous_state("carina-rs/aws");
        let listing = |yanked| RegistryVersions {
            sequence: Some(4),
            valid_until: Some("2999-01-01T00:00:00Z".into()),
            versions: vec![RegistryVersion {
                version: "0.4.0".into(),
                yanked,
            }],
        };

        let rollback = match ValidatedRegistryListing::validate(
            &source,
            &listing(true),
            &locked,
            previous_sequence_state,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        ) {
            Ok(_) => panic!("a sequence rollback must be refused"),
            Err(error) => error,
        };
        assert!(
            rollback.contains("registry sequence rollback"),
            "{rollback}"
        );
        assert!(
            rollback.contains("`carina providers re-bootstrap carina-rs/aws`"),
            "{rollback}"
        );

        let rollback_and_yank = match ValidatedRegistryListing::validate(
            &source,
            &listing(false),
            &locked,
            previous_sequence_state,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        ) {
            Ok(_) => panic!("a rollback that also drops a yank must report both refusals"),
            Err(error) => error,
        };
        assert!(
            rollback_and_yank.contains("registry sequence rollback"),
            "{rollback_and_yank}"
        );
        assert!(
            rollback_and_yank.contains("registry yanked flag disappeared"),
            "{rollback_and_yank}"
        );
        assert!(
            !rollback_and_yank.contains("carina providers re-bootstrap"),
            "{rollback_and_yank}"
        );
        assert!(
            rollback_and_yank
                .contains("No sanctioned recovery operation clears all of these refusals."),
            "{rollback_and_yank}"
        );
    }

    #[test]
    fn registry_recoveries_are_independent_and_order_independent() {
        let original = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        let original_registry = original.provider[0].registry.as_ref().unwrap().clone();

        let mut repin_only = original.clone();
        repin_only
            .prepare_registry_identity_repin("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        let repinned_registry = repin_only.provider[0].registry.as_ref().unwrap();
        assert_eq!(repinned_registry.sequence, original_registry.sequence);
        assert_eq!(
            repinned_registry.sequence_anchor,
            original_registry.sequence_anchor
        );

        let mut rebootstrap_only = original.clone();
        rebootstrap_only
            .prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        let rebootstrap_registry = rebootstrap_only.provider[0].registry.as_ref().unwrap();
        assert_eq!(rebootstrap_registry.signature, original_registry.signature);
        assert!(rebootstrap_registry.signature.is_required());

        let mut repin_then_rebootstrap = original.clone();
        repin_then_rebootstrap
            .prepare_registry_identity_repin("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        repin_then_rebootstrap
            .prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();

        let mut rebootstrap_then_repin = original.clone();
        rebootstrap_then_repin
            .prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        rebootstrap_then_repin
            .prepare_registry_identity_repin("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();

        assert_eq!(
            repin_then_rebootstrap.to_toml_string().unwrap(),
            rebootstrap_then_repin.to_toml_string().unwrap(),
            "the two recovery operations must commute"
        );

        let mut expected = original;
        let expected_registry = expected.provider[0].registry.as_mut().unwrap();
        expected_registry.sequence = RegistrySequence::Absent;
        expected_registry.sequence_anchor = RegistrySequenceAnchor::ResetPending;
        expected_registry.signature =
            RegistrySignatureProtection::Required(SignerPinState::Unpinned);
        assert_eq!(
            repin_then_rebootstrap.to_toml_string().unwrap(),
            expected.to_toml_string().unwrap(),
            "running both recoveries must change exactly freshness and the identity pin"
        );

        let final_entry = &repin_then_rebootstrap.provider[0];
        let final_registry = final_entry.registry.as_ref().unwrap();
        assert_eq!(final_entry.sha256, "pinned-shasum");
        assert!(final_registry.yanked_versions.contains("0.4.0"));
        assert!(final_registry.valid_until_present);
        assert!(final_registry.transparency_log_present);
    }

    #[test]
    fn no_recovery_operation_clears_a_disappeared_yanked_flag() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"unchanged yanked-state artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let versions_url = "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions";
        let http = registry_http(ARTIFACT, &shasum).json(
            versions_url,
            r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.4.0","protocols":["1"]}]}"#,
        );
        let original = lock_with_registry_security_state(current_signature_pin());

        for operation in ProviderRecovery::ALL {
            let mut recovered = original.clone();
            match operation {
                ProviderRecovery::Rebootstrap => recovered
                    .prepare_registry_rebootstrap("carina-rs/aws")
                    .unwrap()
                    .commit()
                    .unwrap(),
                ProviderRecovery::IdentityRepin => recovered
                    .prepare_registry_identity_repin("carina-rs/aws")
                    .unwrap()
                    .commit()
                    .unwrap(),
            }
            let error = resolve_provider_with_http(
                &user_dirs,
                dir.path(),
                &provider_source("carina-rs/aws"),
                "0.5.0",
                "aws",
                &mut recovered,
                &http,
            )
            .expect_err("provider recovery must preserve the recorded yank");
            assert!(error.contains("yanked flag disappeared"), "{error}");
            assert!(
                error.contains("No sanctioned recovery operation clears this refusal."),
                "{error}"
            );
        }

        let mut recovered = original;
        recovered
            .prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap()
            .commit();
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut recovered,
            &http,
        )
        .expect_err("discovery recovery must preserve the recorded yank");
        assert!(error.contains("yanked flag disappeared"), "{error}");
        assert!(
            error.contains("No sanctioned recovery operation clears this refusal."),
            "{error}"
        );
    }

    #[test]
    fn prepared_registry_rebootstrap_clears_pair_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));

        let recovery = lock.prepare_registry_rebootstrap("carina-rs/aws").unwrap();
        let discarded = recovery.freshness();

        assert_eq!(discarded.sequence, Some(7));
        assert_eq!(discarded.sequence_anchor, Some(5));
        recovery.commit().unwrap();
        assert_eq!(
            lock.known_registry_ratchets("carina-rs/aws")
                .unwrap()
                .sequence,
            RegistrySequence::Absent
        );
        assert_eq!(
            lock.registry_sequence_anchor("carina-rs/aws"),
            Some(RegistrySequenceAnchor::ResetPending)
        );

        lock.save(&lock_path).unwrap();
        let saved = fs::read_to_string(&lock_path).unwrap();
        assert!(saved.starts_with("version = 6\n"), "{saved}");
        assert!(
            saved.contains("sequence_anchor_reset_pending = true"),
            "{saved}"
        );
        let reloaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(
            reloaded
                .known_registry_ratchets("carina-rs/aws")
                .unwrap()
                .sequence,
            RegistrySequence::Absent
        );
        assert_eq!(
            reloaded.registry_sequence_anchor("carina-rs/aws"),
            Some(RegistrySequenceAnchor::ResetPending)
        );
        assert_eq!(
            reloaded.registry_sequence_previous_state("carina-rs/aws"),
            RegistrySequencePreviousState::ResetPending
        );
    }

    #[test]
    fn prepared_unpinned_rebootstrap_remains_first_contact() {
        let source = "carina-rs/aws";
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let mut lock = LockFile::default();
        lock.unpinned_registry_ratchets
            .merge(
                source.into(),
                RegistryRatchets {
                    sequence: RegistrySequence::Present(7),
                    ..RegistryRatchets::default()
                },
            )
            .unwrap();

        let recovery = lock.prepare_registry_rebootstrap(source).unwrap();
        assert_eq!(
            recovery.freshness(),
            RegistryFreshness {
                sequence: Some(7),
                sequence_anchor: None,
            }
        );
        recovery.commit().unwrap();

        assert_eq!(
            lock.known_registry_ratchets(source).unwrap().sequence,
            RegistrySequence::Absent
        );
        assert_eq!(lock.registry_sequence_anchor(source), None);

        lock.save(&lock_path).unwrap();
        let saved = fs::read_to_string(&lock_path).unwrap();
        assert!(!saved.contains("sequence_anchor"), "{saved}");
        let reloaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(
            reloaded.registry_sequence_previous_state(source),
            RegistrySequencePreviousState::FirstContact
        );
    }

    #[test]
    fn dropping_prepared_recoveries_leaves_the_lock_unchanged() {
        let mut lock = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        let before = lock.known_registry_ratchets("carina-rs/aws").unwrap();
        let before_anchor = lock.registry_sequence_anchor("carina-rs/aws");

        drop(
            lock.prepare_registry_identity_repin("carina-rs/aws")
                .unwrap(),
        );
        assert_eq!(
            lock.known_registry_ratchets("carina-rs/aws").unwrap(),
            before
        );
        assert_eq!(
            lock.registry_sequence_anchor("carina-rs/aws"),
            before_anchor
        );

        drop(lock.prepare_registry_rebootstrap("carina-rs/aws").unwrap());
        assert_eq!(
            lock.known_registry_ratchets("carina-rs/aws").unwrap(),
            before
        );
        assert_eq!(
            lock.registry_sequence_anchor("carina-rs/aws"),
            before_anchor
        );
    }

    fn observe_provider_lock_state(lock: &LockFile, state: ProviderLockState) -> String {
        let entry = lock
            .find_by_source("carina-rs/aws")
            .expect("fixture provider must remain present");
        let registry = entry
            .registry
            .as_ref()
            .expect("fixture provider must remain registry-hosted");
        match state {
            ProviderLockState::SequenceObservation => {
                format!("{:?}", registry.sequence.value())
            }
            ProviderLockState::SequenceReferencePoint => {
                format!("{:?}", registry.sequence_anchor.value())
            }
            ProviderLockState::SequencePresence => {
                matches!(registry.sequence, RegistrySequence::Present(_)).to_string()
            }
            ProviderLockState::SignerPins => format!("{:?}", registry.signature.pin_state()),
            ProviderLockState::SignaturePresence => registry.signature.is_required().to_string(),
            ProviderLockState::ValidUntilPresence => registry.valid_until_present.to_string(),
            ProviderLockState::TransparencyLogPresence => {
                registry.transparency_log_present.to_string()
            }
            ProviderLockState::YankedFlag => format!("{:?}", registry.yanked_versions),
            ProviderLockState::ShasumPin => entry.sha256.clone(),
            ProviderLockState::HostnamePin => registry.resolved_hostname.to_string(),
            ProviderLockState::StableSourceRefRule => "stable-source-ref-rule".into(),
        }
    }

    fn observe_host_lock_state(lock: &LockFile, state: HostLockState) -> String {
        let discovery = &lock
            .registry_host
            .get("registry.carina-rs.dev")
            .expect("fixture host must remain present")
            .discovery;
        match state {
            HostLockState::DiscoveryPin => match discovery {
                RegistryDiscoveryPinState::Pinned(pin) => format!("{pin:?}"),
                RegistryDiscoveryPinState::Unpinned(_)
                | RegistryDiscoveryPinState::MigrationPendingAuthorization(_) => "absent".into(),
            },
            HostLockState::LegacyDiscoveryValues => match discovery {
                RegistryDiscoveryPinState::MigrationPendingAuthorization(pins) => {
                    format!("{pins:?}")
                }
                RegistryDiscoveryPinState::Pinned(_) | RegistryDiscoveryPinState::Unpinned(_) => {
                    "absent".into()
                }
            },
        }
    }

    fn changed_provider_lock_states(before: &LockFile, after: &LockFile) -> Vec<ProviderLockState> {
        ProviderLockState::ALL
            .into_iter()
            .filter(|state| {
                observe_provider_lock_state(before, *state)
                    != observe_provider_lock_state(after, *state)
            })
            .collect()
    }

    fn changed_host_lock_states(before: &LockFile, after: &LockFile) -> Vec<HostLockState> {
        HostLockState::ALL
            .into_iter()
            .filter(|state| {
                observe_host_lock_state(before, *state) != observe_host_lock_state(after, *state)
            })
            .collect()
    }

    fn current_signature_pin() -> RegistrySignatureProtection {
        RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
            source: SourcePin {
                oidc_issuer: "issuer-a".into(),
                repository_owner_id: "owner-a".into(),
                repository_id: "repo-a".into(),
            },
            workflows: WorkflowPins::Both {
                stable: WorkflowPin("stable.yml".into()),
                prerelease: WorkflowPin("prerelease.yml".into()),
            },
        }))
    }

    #[test]
    fn recovery_mapping_matches_real_lock_state_transitions() {
        for operation in ProviderRecovery::ALL {
            let before = lock_with_registry_security_state(current_signature_pin());
            let mut after = before.clone();
            match operation {
                ProviderRecovery::Rebootstrap => after
                    .prepare_registry_rebootstrap("carina-rs/aws")
                    .unwrap()
                    .commit()
                    .unwrap(),
                ProviderRecovery::IdentityRepin => after
                    .prepare_registry_identity_repin("carina-rs/aws")
                    .unwrap()
                    .commit()
                    .unwrap(),
            }
            let expected = ProviderLockState::ALL
                .into_iter()
                .filter(|state| state.cleared_by() == Some(operation))
                .collect::<Vec<_>>();
            assert_eq!(changed_provider_lock_states(&before, &after), expected);
            for state in HostLockState::ALL {
                assert_eq!(
                    observe_host_lock_state(&after, state),
                    observe_host_lock_state(&before, state),
                    "provider recovery {operation:?} changed host state {state:?}"
                );
            }
        }

        let before = lock_with_registry_security_state(signature_pin("identity-a", "issuer-a"));
        let mut after = before.clone();
        after
            .prepare_registry_identity_repin("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        let expected = ProviderLockState::ALL
            .into_iter()
            .filter(|state| state.cleared_by() == Some(ProviderRecovery::IdentityRepin))
            .collect::<Vec<_>>();
        assert_eq!(
            changed_provider_lock_states(&before, &after),
            expected,
            "all current signer pins must clear together"
        );
        for state in HostLockState::ALL {
            assert_eq!(
                observe_host_lock_state(&after, state),
                observe_host_lock_state(&before, state),
                "identity re-pin changed host state {state:?}"
            );
        }

        let before = lock_with_registry_security_state(current_signature_pin());
        let mut after = before.clone();
        after
            .prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap()
            .commit();
        assert_eq!(
            changed_host_lock_states(&before, &after),
            vec![HostLockState::DiscoveryPin]
        );
        assert_eq!(
            HostLockState::DiscoveryPin.cleared_by(),
            Some(HostRecovery::DiscoveryRepin)
        );
        assert!(
            changed_provider_lock_states(&before, &after).is_empty(),
            "discovery re-pin changed provider-owned state"
        );

        let before = LockFile::from_toml_str(
            pending_discovery_lock_toml(),
            Path::new("carina-providers.lock"),
        )
        .unwrap();
        let mut after = before.clone();
        after
            .prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap()
            .commit();
        assert_eq!(
            changed_host_lock_states(&before, &after),
            vec![HostLockState::LegacyDiscoveryValues]
        );
        assert_eq!(
            HostLockState::LegacyDiscoveryValues.cleared_by(),
            Some(HostRecovery::DiscoveryRepin)
        );
        assert!(
            changed_provider_lock_states(&before, &after).is_empty(),
            "legacy discovery re-pin changed provider-owned state"
        );
    }

    #[test]
    fn lock_state_all_inventories_are_complete_and_ordered() {
        assert_eq!(
            ProviderLockState::ALL
                .into_iter()
                .map(ProviderLockState::index)
                .collect::<Vec<_>>(),
            (0..PROVIDER_LOCK_STATE_COUNT).collect::<Vec<_>>()
        );
        assert_eq!(
            HostLockState::ALL
                .into_iter()
                .map(HostLockState::index)
                .collect::<Vec<_>>(),
            (0..HOST_LOCK_STATE_COUNT).collect::<Vec<_>>()
        );
    }

    #[test]
    fn recovery_operations_clear_exactly_the_protocol_states() {
        let states_cleared_by = |operation| {
            ProviderLockState::ALL
                .into_iter()
                .filter(|state| state.cleared_by() == Some(operation))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            states_cleared_by(ProviderRecovery::Rebootstrap),
            vec![
                ProviderLockState::SequenceObservation,
                ProviderLockState::SequenceReferencePoint,
                ProviderLockState::SequencePresence,
            ]
        );
        assert_eq!(
            states_cleared_by(ProviderRecovery::IdentityRepin),
            vec![ProviderLockState::SignerPins]
        );
        assert_eq!(
            HostLockState::ALL
                .into_iter()
                .filter(|state| state.cleared_by() == Some(HostRecovery::DiscoveryRepin))
                .collect::<Vec<_>>(),
            vec![
                HostLockState::DiscoveryPin,
                HostLockState::LegacyDiscoveryValues,
            ]
        );

        for state in ProviderLockState::ALL {
            let clearing_operations = ProviderRecovery::ALL
                .into_iter()
                .filter(|operation| state.cleared_by() == Some(*operation))
                .count();
            assert!(clearing_operations <= 1, "provider state {state:?}");
        }
        for state in HostLockState::ALL {
            let clearing_operations = HostRecovery::ALL
                .into_iter()
                .filter(|operation| state.cleared_by() == Some(*operation))
                .count();
            assert!(clearing_operations <= 1, "host state {state:?}");
        }
    }

    #[repr(usize)]
    enum RegistryRefusalVariantIndex {
        SequenceFieldDisappeared,
        SequenceRollback,
        SequenceFastForward,
        YankedFlagDisappeared,
        ValidUntilFieldDisappeared,
        DiscoveryMigrationAuthorizationRequired,
        DiscoveryPinMismatch,
        ShasumPinMismatch,
        HostnamePinMismatch,
        SignatureFieldDisappeared,
        TransparencyLogFieldDisappeared,
        Signer,
        Count,
    }

    const REFUSAL_VARIANT_COUNT: usize = RegistryRefusalVariantIndex::Count as usize;

    fn registry_refusal_variant_index(refusal: &RegistryRefusal) -> usize {
        match refusal {
            RegistryRefusal::SequenceFieldDisappeared { .. } => {
                RegistryRefusalVariantIndex::SequenceFieldDisappeared as usize
            }
            RegistryRefusal::SequenceRollback { .. } => {
                RegistryRefusalVariantIndex::SequenceRollback as usize
            }
            RegistryRefusal::SequenceFastForward { .. } => {
                RegistryRefusalVariantIndex::SequenceFastForward as usize
            }
            RegistryRefusal::YankedFlagDisappeared { .. } => {
                RegistryRefusalVariantIndex::YankedFlagDisappeared as usize
            }
            RegistryRefusal::ValidUntilFieldDisappeared { .. } => {
                RegistryRefusalVariantIndex::ValidUntilFieldDisappeared as usize
            }
            RegistryRefusal::DiscoveryMigrationAuthorizationRequired { .. } => {
                RegistryRefusalVariantIndex::DiscoveryMigrationAuthorizationRequired as usize
            }
            RegistryRefusal::DiscoveryPinMismatch { .. } => {
                RegistryRefusalVariantIndex::DiscoveryPinMismatch as usize
            }
            RegistryRefusal::ShasumPinMismatch { .. } => {
                RegistryRefusalVariantIndex::ShasumPinMismatch as usize
            }
            RegistryRefusal::HostnamePinMismatch { .. } => {
                RegistryRefusalVariantIndex::HostnamePinMismatch as usize
            }
            RegistryRefusal::SignatureFieldDisappeared { .. } => {
                RegistryRefusalVariantIndex::SignatureFieldDisappeared as usize
            }
            RegistryRefusal::TransparencyLogFieldDisappeared { .. } => {
                RegistryRefusalVariantIndex::TransparencyLogFieldDisappeared as usize
            }
            RegistryRefusal::Signer { .. } => RegistryRefusalVariantIndex::Signer as usize,
        }
    }

    fn expected_recovery_kind(refusal: &RegistryRefusal) -> Option<RecoveryKind> {
        match refusal {
            RegistryRefusal::SequenceFieldDisappeared { .. }
            | RegistryRefusal::SequenceRollback { .. }
            | RegistryRefusal::SequenceFastForward { .. } => Some(RecoveryKind::Rebootstrap),
            RegistryRefusal::YankedFlagDisappeared { .. }
            | RegistryRefusal::ValidUntilFieldDisappeared { .. }
            | RegistryRefusal::ShasumPinMismatch { .. }
            | RegistryRefusal::HostnamePinMismatch { .. }
            | RegistryRefusal::SignatureFieldDisappeared { .. }
            | RegistryRefusal::TransparencyLogFieldDisappeared { .. } => None,
            RegistryRefusal::DiscoveryMigrationAuthorizationRequired { .. }
            | RegistryRefusal::DiscoveryPinMismatch { .. } => Some(RecoveryKind::DiscoveryRepin),
            RegistryRefusal::Signer { rejection, .. } => match rejection {
                SignerRejection::StableSourceRef { .. } => None,
                SignerRejection::SourceMismatch { .. } | SignerRejection::Workflow { .. } => {
                    Some(RecoveryKind::IdentityRepin)
                }
            },
        }
    }

    fn registry_refusal_samples() -> Vec<RegistryRefusal> {
        let provider_target = ProviderRefusalTarget::new("carina-rs/aws", "infra/foo");
        let host_target = HostRefusalTarget::new("registry.carina-rs.dev", "infra/foo");
        let source_pin = SourcePin {
            oidc_issuer: "issuer-a".into(),
            repository_owner_id: "owner-a".into(),
            repository_id: "repo-a".into(),
        };
        let other_source_pin = SourcePin {
            oidc_issuer: "issuer-b".into(),
            repository_owner_id: "owner-b".into(),
            repository_id: "repo-b".into(),
        };
        let inventory_samples = vec![
            RegistryRefusal::SequenceFieldDisappeared {
                target: provider_target.clone(),
            },
            RegistryRefusal::SequenceRollback {
                previous: 7,
                current: 6,
                target: provider_target.clone(),
            },
            RegistryRefusal::SequenceFastForward {
                anchor: 7,
                current: 1_000_008,
                target: provider_target.clone(),
            },
            RegistryRefusal::YankedFlagDisappeared {
                versions: vec!["0.4.0".into()],
                target: provider_target.clone(),
            },
            RegistryRefusal::ValidUntilFieldDisappeared {
                target: provider_target.clone(),
            },
            RegistryRefusal::DiscoveryMigrationAuthorizationRequired {
                target: host_target.clone(),
            },
            RegistryRefusal::DiscoveryPinMismatch {
                pinned: "https://registry.carina-rs.dev/v1/providers/".into(),
                resolved: "https://registry.carina-rs.dev/v2/providers/".into(),
                target: host_target,
            },
            RegistryRefusal::ShasumPinMismatch {
                version: "0.5.0".into(),
                locked: "locked-shasum".into(),
                resolved: "resolved-shasum".into(),
                intent: PublishedVersionIntent::Version,
                target: provider_target.clone(),
            },
            RegistryRefusal::HostnamePinMismatch {
                locked: "registry.carina-rs.dev".into(),
                resolved: "registry.example.test".into(),
                target: provider_target.clone(),
            },
            RegistryRefusal::SignatureFieldDisappeared {
                target: provider_target.clone(),
            },
            RegistryRefusal::TransparencyLogFieldDisappeared {
                target: provider_target.clone(),
            },
            RegistryRefusal::Signer {
                rejection: SignerRejection::SourceMismatch {
                    expected: Box::new(source_pin),
                    actual: Box::new(other_source_pin),
                },
                target: provider_target.clone(),
            },
        ];

        // A new refusal fails to compile until it has an index arm. Giving that
        // arm a new index increases the count, so omitting its sample makes this
        // contiguous inventory assertion fail.
        let sample_indices = inventory_samples
            .iter()
            .map(registry_refusal_variant_index)
            .collect::<Vec<_>>();
        assert_eq!(
            sample_indices,
            (0..REFUSAL_VARIANT_COUNT).collect::<Vec<_>>()
        );
        let mut samples = inventory_samples;
        samples.extend([
            RegistryRefusal::Signer {
                rejection: SignerRejection::Workflow {
                    channel: ReleaseChannel::Stable,
                    expected: WorkflowPin("expected.yml".into()),
                    actual: WorkflowPin("actual.yml".into()),
                },
                target: provider_target.clone(),
            },
            RegistryRefusal::Signer {
                rejection: SignerRejection::StableSourceRef {
                    expected: "refs/tags/v0.5.0".into(),
                    actual: "refs/tags/v0.5.1".into(),
                },
                target: provider_target,
            },
        ]);
        samples
    }

    #[test]
    fn registry_refusals_render_only_the_recovery_derived_from_their_cause() {
        for refusal in registry_refusal_samples() {
            let recovery = refusal.recovery();
            let rendered = refusal.to_string();
            assert_eq!(
                recovery.map(|remediation| remediation.kind()),
                expected_recovery_kind(&refusal),
                "fixed protocol recovery mapping for {refusal:?}"
            );

            match recovery {
                Some(remediation) => {
                    assert!(
                        !rendered.contains("No sanctioned recovery operation clears this refusal."),
                        "{rendered}"
                    );
                    let command = remediation.command().to_string();
                    assert_eq!(
                        rendered.matches(&command).count(),
                        1,
                        "expected command {command:?} exactly once in {rendered:?}"
                    );
                }
                None if matches!(refusal, RegistryRefusal::ShasumPinMismatch { .. }) => {
                    assert!(
                        rendered.contains("A published version must not change."),
                        "{rendered}"
                    );
                    assert!(
                        rendered.contains("carina init --upgrade infra/foo"),
                        "{rendered}"
                    );
                    assert!(
                        !rendered.contains("No sanctioned recovery operation"),
                        "{rendered}"
                    );
                }
                None => {
                    assert!(
                        rendered.contains("No sanctioned recovery operation clears this refusal."),
                        "{rendered}"
                    );
                }
            }

            for subcommand in [
                "providers re-bootstrap",
                "providers repin-identity",
                "providers repin-discovery",
            ] {
                let expected_count = usize::from(
                    recovery.is_some_and(|remediation| remediation.subcommand() == subcommand),
                );
                assert_eq!(
                    rendered.matches(subcommand).count(),
                    expected_count,
                    "{subcommand:?} command count in {rendered:?}"
                );
            }
        }
    }

    #[test]
    fn registry_refusal_collection_preserves_single_output_and_deduplicates_recovery() {
        let target = ProviderRefusalTarget::new("carina-rs/aws", "infra/foo");
        let rollback = RegistryRefusal::SequenceRollback {
            previous: 7,
            current: 6,
            target: target.clone(),
        };
        assert_eq!(
            RegistryRefusals::new(rollback.clone()).to_string(),
            rollback.to_string()
        );

        let mut refusals = Some(RegistryRefusals::new(rollback));
        RegistryRefusals::insert(
            &mut refusals,
            RegistryRefusal::SequenceFieldDisappeared {
                target: target.clone(),
            },
        );
        RegistryRefusals::insert(
            &mut refusals,
            RegistryRefusal::SequenceFastForward {
                anchor: 7,
                current: 1_000_008,
                target,
            },
        );
        let rendered = refusals.unwrap().to_string();
        assert!(rendered.contains("sequence rollback"), "{rendered}");
        assert!(
            rendered.contains("sequence field disappeared"),
            "{rendered}"
        );
        assert!(rendered.contains("sequence fast-forward"), "{rendered}");
        assert_eq!(
            rendered.matches("carina providers re-bootstrap").count(),
            1,
            "{rendered}"
        );
        assert!(
            !rendered.contains("No sanctioned recovery operation"),
            "{rendered}"
        );
    }

    #[test]
    fn rebootstrap_remediation_names_every_cleared_sequence_state() {
        let rendered = RegistryRefusal::SequenceFieldDisappeared {
            target: ProviderRefusalTarget::new("carina-rs/aws", "."),
        }
        .to_string();

        assert!(
            rendered.contains("persisted sequence observation, anchor and presence record"),
            "{rendered}"
        );
    }

    #[test]
    fn recovery_remediations_name_operations_without_lock_entry_deletion_advice() {
        let refusals = registry_refusal_samples();
        for subcommand in [
            "providers re-bootstrap",
            "providers repin-identity",
            "providers repin-discovery",
        ] {
            let refusal = refusals
                .iter()
                .find(|refusal| {
                    refusal
                        .recovery()
                        .is_some_and(|remediation| remediation.subcommand() == subcommand)
                })
                .expect("every recovery operation needs a refusal sample");
            let remediation = refusal.to_string();
            let expected_command = refusal
                .recovery()
                .expect("selected refusal has a recovery")
                .command()
                .to_string();
            assert!(
                remediation.contains(&format!("`{expected_command}`")),
                "{remediation}"
            );
            let remediation = remediation.to_ascii_lowercase();
            assert!(!remediation.contains("delete"), "{remediation}");
            assert!(!remediation.contains("remove"), "{remediation}");
            assert!(!remediation.contains("lock entry"), "{remediation}");
        }

        let default = RegistryRefusal::Signer {
            rejection: SignerRejection::Workflow {
                channel: ReleaseChannel::Stable,
                expected: WorkflowPin("before.yml".into()),
                actual: WorkflowPin("after.yml".into()),
            },
            target: ProviderRefusalTarget::new("carina-rs/aws", "."),
        }
        .to_string();
        assert!(
            default.contains("`carina providers repin-identity carina-rs/aws`"),
            "{default}"
        );
        assert!(!default.contains("carina-rs/aws ."), "{default}");
    }

    #[test]
    fn registry_ratchet_storage_load_attaches_unpinned_to_provider() {
        let serialized = r#"version = 6

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = true

[registry_host."registry.carina-rs.dev".discovery_values]
"providers.v1" = "https://registry.carina-rs.dev/v1/providers/"

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "version"
version = "0.5.0"
sha256 = "abc"

[provider.registry]
resolved_hostname = "registry.carina-rs.dev"
sequence_present = false
sequence_anchor_established = false
valid_until_present = false
signature_state = "not_required"
transparency_log_present = false

[unpinned_registry_ratchets."carina-rs/aws"]
sequence_present = true
sequence = 7
valid_until_present = true
yanked_versions = ["0.4.0"]
signature_state = "required_current"
source_oidc_issuer = "issuer-a"
source_repository_owner_id = "owner"
source_repository_id = "identity-a"
stable_workflow = "release.yml"
transparency_log_present = true
"#;

        let lock = LockFile::from_toml_str(serialized, Path::new("carina-providers.lock")).unwrap();
        let registry = lock.provider[0].registry.as_ref().unwrap();
        assert_eq!(registry.sequence.value(), Some(7));
        assert!(registry.valid_until_present);
        assert!(registry.yanked_versions.contains("0.4.0"));
        assert_eq!(registry.signature, signature_pin("identity-a", "issuer-a"));
        assert!(registry.transparency_log_present);
        assert!(lock.unpinned_registry_ratchets.is_empty());
        assert!(
            !lock
                .to_toml_string()
                .unwrap()
                .contains("[unpinned_registry_ratchets."),
            "load-time attachment must leave each source in one persisted location"
        );
    }

    #[test]
    fn unpinned_observations_cannot_reset_a_pinned_sequence_anchor() {
        let source_name = "carina-rs/aws";
        let source = registry_source(source_name);
        let mut lock = lock_with_registry_security_state(RegistrySignatureProtection::NotRequired);
        let registry = lock.provider[0].registry.as_mut().unwrap();
        registry.sequence = RegistrySequence::Present(10);
        registry.sequence_anchor = RegistrySequenceAnchor::Established(10);
        lock.unpinned_registry_ratchets
            .merge(
                source_name.into(),
                RegistryRatchets {
                    sequence: RegistrySequence::Present(11),
                    ..RegistryRatchets::default()
                },
            )
            .unwrap();

        let serialized = lock.to_toml_string().unwrap();
        let lock =
            LockFile::from_toml_str(&serialized, Path::new("carina-providers.lock")).unwrap();
        assert!(lock.unpinned_registry_ratchets.is_empty());
        assert_eq!(
            lock.find_registry_by_source(source_name)
                .unwrap()
                .sequence_anchor,
            RegistrySequenceAnchor::Established(10)
        );

        let locked = lock.known_registry_ratchets(source_name).unwrap();
        let error = ValidatedRegistryListing::validate(
            &source,
            &RegistryVersions {
                sequence: Some(1),
                valid_until: Some("2999-01-01T00:00:00Z".into()),
                versions: Vec::new(),
            },
            &locked,
            lock.registry_sequence_previous_state(source_name),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        )
        .expect_err("an unpinned observation must not disable the pinned rollback floor");

        assert!(error.contains("registry sequence rollback"), "{error}");
        assert!(error.contains("previous 10, got 1"), "{error}");
    }

    #[test]
    fn registry_ratchet_storage_store_clears_shadow_for_pinned_provider() {
        let source = "carina-rs/aws";
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source(source),
                    version: "0.5.0".into(),
                    constraint: None,
                },
                sha256: "abc".into(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Absent,
                    sequence_anchor: RegistrySequenceAnchor::Unestablished,
                    valid_until_present: false,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: RegistrySignatureProtection::NotRequired,
                    transparency_log_present: false,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        let observed = RegistryRatchets {
            sequence: RegistrySequence::Present(7),
            valid_until_present: true,
            ..RegistryRatchets::default()
        };
        lock.unpinned_registry_ratchets
            .merge(source.into(), observed.clone())
            .unwrap();

        lock.store_registry_ratchets(source, observed).unwrap();

        assert!(lock.unpinned_registry_ratchets.get(source).is_none());
        let registry = lock.provider[0].registry.as_ref().unwrap();
        assert_eq!(registry.sequence.value(), Some(7));
        assert!(registry.valid_until_present);
    }

    #[test]
    fn registry_provider_writes_always_create_referenced_host_records() {
        let lock = LockFile::default();
        let dir = tempfile::tempdir().unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
        )
        .unwrap();
        let mut lock = install_lock.guard_lock_file_for_test(lock);

        for (name, source, hostname) in [
            ("aws", "carina-rs/aws", "registry.carina-rs.dev"),
            (
                "random",
                "registry.example.test/acme/random",
                "registry.example.test",
            ),
        ] {
            let registry_source = registry_source(source);
            let validated = ValidatedRegistryListing::validate(
                &registry_source,
                &RegistryVersions {
                    sequence: None,
                    valid_until: None,
                    versions: Vec::new(),
                },
                &RegistryRatchets::default(),
                RegistrySequencePreviousState::FirstContact,
                &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            )
            .unwrap();
            let (_, validated_sequence) = validated.into_parts();
            let mut persistent = PersistentLockFile::new(&mut lock);

            persistent
                .upsert_registry_provider(RegistryProviderLockEntry {
                    name: name.into(),
                    source: source_key(source),
                    kind: LockEntryKind::Version {
                        source: registry_source.clone(),
                        version: "1.0.0".into(),
                        constraint: None,
                    },
                    sha256: format!("{name}-sha256"),
                    registry: resolved_registry(
                        hostname,
                        &format!("https://{hostname}/v1/providers/"),
                    ),
                    validated_sequence,
                })
                .unwrap();

            for entry in &lock.provider {
                let Some(registry) = &entry.registry else {
                    continue;
                };
                assert!(
                    lock.registry_host
                        .contains_key(registry.resolved_hostname()),
                    "registry provider {:?} references missing host {:?}",
                    entry.source(),
                    registry.resolved_hostname()
                );
            }
        }

        assert_eq!(lock.provider.len(), 2);
        assert_eq!(lock.registry_host.len(), 2);
    }

    #[test]
    fn upsert_replaces_existing_entry_by_source() {
        let source = "carina-rs/awscc";
        let mut lock = LockFile::default();
        lock.upsert(version_entry(source, "0.1.0"));
        lock.upsert(version_entry(source, "0.2.0"));

        assert_eq!(lock.provider.len(), 1);
        match &lock.provider[0].kind {
            LockEntryKind::Version { version, .. } => assert_eq!(version, "0.2.0"),
            other => panic!("expected Version variant, got {other:?}"),
        }
    }

    #[test]
    fn lock_upsert_rejects_conflicting_registry_identity_pin() {
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source("carina-rs/aws"),
                    version: "0.5.0".into(),
                    constraint: None,
                },
                sha256: "recorded".into(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(100),
                    sequence_anchor: RegistrySequenceAnchor::Established(100),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: signature_pin("id-a", "issuer-a"),
                    transparency_log_present: true,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();

        let hostile = lock
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.6.0".into(),
                        constraint: None,
                    },
                    sha256: "proposed".into(),
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Absent,
                        sequence_anchor: RegistrySequenceAnchor::Unestablished,
                        valid_until_present: false,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: signature_pin("EVIL", "EVIL-issuer"),
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .expect_err("a conflicting identity pin must be rejected");
        assert_eq!(
            *hostile.left,
            CurrentSignerPins {
                source: SourcePin {
                    oidc_issuer: "EVIL-issuer".into(),
                    repository_owner_id: "owner".into(),
                    repository_id: "EVIL".into()
                },
                workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
            }
        );
        assert_eq!(
            *hostile.right,
            CurrentSignerPins {
                source: SourcePin {
                    oidc_issuer: "issuer-a".into(),
                    repository_owner_id: "owner".into(),
                    repository_id: "id-a".into()
                },
                workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
            }
        );

        let entry = lock.find_by_source("carina-rs/aws").unwrap();
        assert_eq!(
            entry.kind,
            LockEntryKind::Version {
                source: registry_source("carina-rs/aws"),
                version: "0.5.0".into(),
                constraint: None,
            },
            "a conflicting entry must not replace any part of the recorded lock"
        );
        let registry = entry.registry.as_ref().unwrap();
        assert_eq!(registry.sequence, RegistrySequence::Present(100));
        assert!(registry.valid_until_present);
        assert!(registry.transparency_log_present);
        assert_eq!(registry.signature, signature_pin("id-a", "issuer-a"));
    }

    #[test]
    fn sha256_file_matches_known_digest() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test.bin");
        fs::File::create(&file_path)
            .unwrap()
            .write_all(b"hello world")
            .unwrap();
        assert_eq!(
            sha256_file(&carina_core::paths::ResolvedPath::new(&file_path).unwrap()).unwrap(),
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }

    #[test]
    fn registry_checksum_mismatch_hint_uses_project_dir() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir
            .path()
            .join("infra/foo/.carina/providers/carina-rs/aws/1.0.0/aws.wasm");
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, b"tampered").unwrap();

        let source = source_key("github.com/example/provider-widget");
        let expected_sha256 = "00".repeat(32);
        record_test_github_origin_download(&user_dirs, &source, &expected_sha256, None).unwrap();
        let error = hash_and_check(
            &CacheReusePermit::check(&user_dirs, &expected_sha256, &source).unwrap(),
            &carina_core::paths::ResolvedPath::new(&artifact).unwrap(),
            "cached registry provider 'aws'",
            &carina_core::paths::ResolvedPath::new(Path::new("infra/foo")).unwrap(),
        )
        .unwrap_err();

        let actual_sha256 = sha256_bytes(b"tampered");
        assert_eq!(
            error,
            format!(
                "SHA256 mismatch for cached registry provider 'aws'. Expected registry shasum {expected_sha256}, got {actual_sha256}. Re-run `carina init infra/foo` to re-download."
            )
        );
    }

    #[test]
    fn version_cache_checksum_mismatch_hint_uses_project_dir() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("infra/foo");
        let source = "carina-rs/aws";
        let artifact = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(&project_dir).unwrap(),
            &source_key(source),
            "1.0.0",
        );
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, b"tampered").unwrap();
        let mut lock = LockFile::default();
        let mut entry = version_entry(source, "1.0.0");
        entry.sha256 = "00".repeat(32);
        lock.upsert(entry);
        let entry = lock
            .find_by_source_key_and_version(&source_key(source), "1.0.0")
            .unwrap();
        record_verified_registry_origin_download(
            &user_dirs,
            &source_key(source),
            "https://downloads.example.test/aws.wasm",
            &entry.sha256,
            &signed_fixture_pin(),
            &verified_signer(
                SIGNED_FIXTURE_IDENTITY,
                SIGNED_FIXTURE_ISSUER,
                "260157389",
                "123",
                "refs/heads/main",
                "https://github.com/carina-rs/carina-provider-aws/.github/workflows/ci.yml",
            ),
        )
        .unwrap();
        let permit =
            CacheReusePermit::check(&user_dirs, &entry.sha256, &source_key(source)).unwrap();

        let error = VerifiedArtifact::from_cache(
            &permit,
            entry,
            "aws",
            &ProviderInstallLock::acquire(
                &carina_core::paths::ResolvedPath::new(&project_dir).unwrap(),
            )
            .unwrap(),
        )
        .unwrap_err()
        .to_string();

        assert!(
            error.contains(&format!(
                "Run `carina init {}` to discard the mismatched copy, then run it again to download a verified one.",
                project_dir.display()
            )),
            "{error}"
        );
    }

    #[test]
    fn lock_constraint_hint_uses_project_dir_and_omits_dot() {
        let render = |project_dir: &Path| {
            LockConstraintError::ConstraintMismatch {
                provider: "aws".into(),
                locked_version: "1.0.0".into(),
                constraint: "^2".into(),
                project_dir: project_dir.to_path_buf(),
            }
            .to_string()
        };

        let nested = render(Path::new("infra/foo"));
        assert!(
            nested.contains("Run `carina init --upgrade infra/foo` to resolve"),
            "{nested}"
        );

        let default = render(Path::new("."));
        assert!(
            default.contains("Run `carina init --upgrade` to resolve"),
            "{default}"
        );
        assert!(!default.contains("carina init --upgrade ."), "{default}");
    }

    /// `find` and `find_by_source_and_sha` now pattern-match on the kind, so a
    /// revision-mode entry never matches a version-mode query and vice versa.
    /// This is the type-level replacement for the runtime guard in #2028.
    #[test]
    fn find_queries_respect_entry_kind() {
        let source = "github.com/carina-rs/carina-provider-awscc";
        let sha = commit_sha(TEST_COMMIT_SHA);
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(source, "main", sha.as_str()));

        // Version-mode query does not match a revision entry.
        assert!(lock.find(source, "0.5.2").is_none());
        // Revision-by-sha query matches.
        assert!(lock.find_by_source_and_sha(source, &sha).is_some());

        // Reverse: version-mode entry doesn't answer a revision query.
        let mut lock = LockFile::default();
        lock.upsert(github_release_entry(source, "0.5.2"));
        assert!(lock.find(source, "0.5.2").is_some());
        assert!(lock.find_by_source_and_sha(source, &sha).is_none());
    }

    /// #2028 regression: revision-mode entries cannot cross the typed GitHub
    /// release reuse boundary.
    #[test]
    fn try_reuse_skips_revision_mode_entry() {
        let source = "github.com/carina-rs/carina-provider-awscc";
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(source, "main", TEST_COMMIT_SHA));

        assert!(
            try_reuse_locked_github_release(&source_key(source), None, &lock)
                .unwrap()
                .is_none(),
            "revision-mode lock entries must not be reused for version-mode configs"
        );
    }

    #[test]
    fn try_reuse_rejects_registry_revision_lock_in_version_mode() {
        let source = "carina-rs/aws";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::RegistryRevision {
                source: registry_source(source),
                revision: "main".into(),
                version: "0.0.0-main.10.bbb".into(),
            },
            sha256: "abc".into(),
            registry: None,
        });

        assert!(
            try_reuse_locked_registry_version(&source_key(source), None, &lock).is_none(),
            "unconstrained version-mode configs must not reuse registry-revision locks"
        );
    }

    #[test]
    fn try_reuse_accepts_plain_version_lock_without_constraint() {
        let source = "carina-rs/aws";
        let mut lock = LockFile::default();
        lock.upsert(version_entry(source, "0.5.0"));

        assert_eq!(
            try_reuse_locked_registry_version(&source_key(source), None, &lock),
            Some("0.5.0".into())
        );
    }

    #[test]
    fn resolve_all_copies_file_provider() {
        let user_dirs = carina_core::TestUserDirs::new();
        let tmp = tempfile::tempdir().unwrap();
        let wasm_path = tmp.path().join("my-provider.wasm");
        fs::write(&wasm_path, b"fake wasm content").unwrap();

        let source = format!("file://{}", wasm_path.display());
        let providers = vec![ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "test".into(),
            source: Some(source.parse().unwrap()),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
            attributes: Default::default(),
            default_tags: Default::default(),
        }];
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        )
        .unwrap();

        let result = resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(&providers),
            LockMode::Normal,
        )
        .unwrap();
        let dest = result.get("test").expect("provider should be resolved");
        assert!(dest.as_path().exists());
        assert!(
            dest.as_path()
                .starts_with(tmp.path().join(".carina/providers/file"))
        );

        let lock = load_lock_file_for_test(&tmp.path().join("carina-providers.lock"))
            .unwrap()
            .unwrap();
        let entry = lock.find_by_source(&source).unwrap();
        assert_eq!(
            entry.kind,
            LockEntryKind::File {
                source: test_file_source(&source)
            }
        );
        assert!(!entry.sha256.is_empty());
    }

    #[test]
    fn upgrade_retains_unconfigured_provider_and_egress_records() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let configured = project.path().join("configured.wasm");
        fs::write(&configured, b"configured provider").unwrap();
        fs::write(
            provider_lock_path(project.path()),
            r#"version = 6

[[provider]]
name = "orphan"
source = "file://orphan.wasm"
mode = "file"
sha256 = "orphan-sha"

[provider.egress]
consent = "explicit"
hosts = ["api.example.com"]
"#,
        )
        .unwrap();
        let config = provider_config(&format!("file://{}", configured.display()), None);
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();

        resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(&[config]),
            LockMode::Upgrade,
        )
        .unwrap();

        let lock = fs::read_to_string(provider_lock_path(project.path())).unwrap();
        assert!(lock.contains("source = \"file://orphan.wasm\""), "{lock}");
        assert!(lock.contains("[provider.egress]"), "{lock}");
        assert!(lock.contains("hosts = [\"api.example.com\"]"), "{lock}");
    }

    #[test]
    fn redeclared_registry_provider_is_checked_against_records_kept_by_upgrade() {
        let signed = |sequence: u64, valid_until: bool, yanked: bool| {
            let listing = format!(
                r#"{{"sequence":{sequence}{},"versions":[{{"version":"0.0.0-main.1","protocols":["1"]}},{{"version":"0.4.0","protocols":["1"]{}}}]}}"#,
                if valid_until {
                    r#","valid_until":"2999-01-01T00:00:00Z""#
                } else {
                    ""
                },
                if yanked { r#","yanked":true"# } else { "" },
            );
            signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(REGISTRY_VERSIONS_URL, &listing)
        };
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        for (case, http, expected_messages) in [
            ("unchanged", signed(7, true, true), &[][..]),
            (
                "lower sequence",
                signed(3, true, true),
                &["registry sequence rollback", "previous 7, got 3"][..],
            ),
            (
                "yanked flag missing",
                signed(8, true, false),
                &["registry yanked flag disappeared"][..],
            ),
            (
                "valid_until missing",
                signed(8, false, true),
                &["registry valid_until field disappeared"][..],
            ),
            (
                "signature missing",
                signed(8, true, true).json(
                    SIGNED_FIXTURE_DOWNLOAD_URL,
                    &format!(
                        r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#,
                    ),
                ),
                &["records signatures as required"][..],
            ),
            (
                "discovery changed",
                signed(8, true, true).json(
                    "https://registry.carina-rs.dev/.well-known/carina.json",
                    r#"{"providers.v1":"/moved/providers/"}"#,
                ),
                &["registry pinned discovery values mismatch"][..],
            ),
        ] {
            let user_dirs = carina_core::TestUserDirs::new();
            let project = tempfile::tempdir().unwrap();
            let file = project.path().join("keep.wasm");
            fs::write(&file, b"keep").unwrap();
            let mut keep = provider_config(&format!("file://{}", file.display()), None);
            keep.name = "keep".into();
            let providers = loading_configs(&[
                provider_config("carina-rs/aws", None),
                keep.clone(),
            ]);
            let lock_path = provider_lock_path(project.path());
            let registry_records = || {
                let lock = load_lock_file_for_test(&lock_path).unwrap().unwrap();
                (
                    toml::to_string(lock.find_by_source("carina-rs/aws").unwrap()).unwrap(),
                    lock.known_registry_ratchets("carina-rs/aws").unwrap(),
                    lock.registry_sequence_anchor("carina-rs/aws"),
                    lock.registry_host,
                )
            };
            resolve_all_with_http(
                &user_dirs,
                project.path(),
                &providers,
                LockMode::Normal,
                &signed(7, true, true),
            )
            .unwrap();
            let before = registry_records();

            // Unconfigured entries keep registry verification records for later declarations.
            resolve_all_with_http(
                &user_dirs,
                project.path(),
                &loading_configs(&[keep]),
                LockMode::Upgrade,
                &FakeRegistryHttp::default(),
            )
            .unwrap();
            assert_eq!(registry_records(), before, "{case}");
            let retained_lock = fs::read(&lock_path).unwrap();

            for mode in [LockMode::Normal, LockMode::Upgrade] {
                fs::write(&lock_path, &retained_lock).unwrap();
                let result =
                    resolve_all_with_http(&user_dirs, project.path(), &providers, mode, &http);
                if expected_messages.is_empty() {
                    result.unwrap_or_else(|error| panic!("{case} ({mode:?}): {error}"));
                } else {
                    let error = result.expect_err(case);
                    for &message in expected_messages {
                        assert!(error.contains(message), "{case} ({mode:?}): {error}");
                    }
                }
            }
        }
    }

    #[test]
    fn registry_version_mismatch_upgrade_preserves_yanked_versions_and_signer_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let project_dir = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
        let lock_path = provider_lock_path(project.path());
        let source = "carina-rs/aws";
        let expected = sha256_bytes(b"pinned 0.4.0 bytes");
        let actual = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let yanked = YankedRegistryVersions::from_serialized(BTreeSet::from(["0.3.0".into()]));
        let signer = signed_fixture_pin();
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "awscc".into(),
                kind: LockEntryKind::Version {
                    source: registry_source(source),
                    version: "0.4.0".into(),
                    constraint: Some("0.4.0".into()),
                },
                sha256: expected.clone(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: yanked.clone(),
                    signature: signer.clone(),
                    transparency_log_present: false,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        lock.save(&lock_path).unwrap();
        let before = fs::read(&lock_path).unwrap();
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200)
            .json(
                REGISTRY_VERSIONS_URL,
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1","protocols":["1"]},{"version":"0.4.0","protocols":["1"]},{"version":"0.3.0","protocols":["1"],"yanked":true}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.4.0/download",
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws.wasm","shasum":"{actual}","shasum_authored_by":"registry"}}"#,
                ),
            );
        let destination = cache_path_wasm(&project_dir, &source_key(source), "0.4.0");
        let mut config = provider_config(source, None);
        config.version = Some(VersionConstraint::parse("0.4.0").unwrap());
        let error = resolve_all_with_http(
            &user_dirs,
            project.path(),
            &loading_configs(&[config.clone()]),
            LockMode::Normal,
            &http,
        )
        .expect_err("a changed registry shasum must fail before downloading");
        assert_eq!(
            error,
            format!(
                "provider 'awscc': registry shasum pin mismatch for {source}@0.4.0: lock has {expected}, registry returned {actual}. A published version must not change. Do not use it; check with the provider's publisher. To move on, set `version` to another, newer release and run `carina init --upgrade {}`.",
                project.path().display(),
            )
        );
        assert!(!destination.exists());
        assert!(!http.was_requested("https://downloads.example.test/aws.wasm"));
        assert_eq!(fs::read(&lock_path).unwrap(), before);
        let preserved = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let entry = preserved.find_by_source(source).unwrap();
        assert_eq!(entry.sha256, expected);
        let registry = entry.registry.as_ref().unwrap();
        assert_eq!(registry.yanked_versions, yanked);
        assert_eq!(registry.signature, signer);

        config.version = Some(VersionConstraint::parse(SIGNED_FIXTURE_VERSION).unwrap());
        let resolved = resolve_all_with_http(
            &user_dirs,
            project.path(),
            &loading_configs(&[config]),
            LockMode::Upgrade,
            &http,
        )
        .unwrap();

        assert_eq!(
            fs::read(resolved.get("awscc").unwrap().as_path()).unwrap(),
            SIGNED_FIXTURE_ARTIFACT
        );
        let lock = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let entry = lock.find_by_source(source).unwrap();
        assert_eq!(
            entry.kind.resolved_version().as_deref(),
            Some(SIGNED_FIXTURE_VERSION)
        );
        assert_eq!(entry.sha256, actual);
        let registry = entry.registry.as_ref().unwrap();
        assert_eq!(registry.yanked_versions, yanked);
        assert_eq!(registry.signature, signer);
    }

    #[test]
    fn registry_staged_download_mismatch_preserves_pin_and_uses_requested_kind() {
        let source = "carina-rs/aws";
        let version = SIGNED_FIXTURE_VERSION;
        for (revision, kind, remedy) in [
            (
                None,
                LockEntryKind::Version {
                    source: registry_source(source),
                    version: version.into(),
                    constraint: Some(version.into()),
                },
                "set `version` to another, newer release and run",
            ),
            (
                Some("main"),
                LockEntryKind::RegistryRevision {
                    source: registry_source(source),
                    revision: "main".into(),
                    version: version.into(),
                },
                "run",
            ),
        ] {
            let user_dirs = carina_core::TestUserDirs::new();
            let project = tempfile::tempdir().unwrap();
            let project_dir = ResolvedPath::new(project.path()).unwrap();
            let lock_path = provider_lock_path(project.path());
            let expected = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
            let body = b"replaced origin bytes";
            let actual = sha256_bytes(body);
            let entry = LockEntry {
                name: "awscc".into(),
                kind,
                sha256: expected.clone(),
                registry: None,
            };
            let mut lock = LockFile::default();
            lock.upsert(entry.clone());
            lock.save(&lock_path).unwrap();
            let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200)
                .downloadable_bytes("https://downloads.example.test/aws.wasm", body);
            let mut config = provider_config(source, revision);
            if revision.is_none() {
                config.version = Some(VersionConstraint::parse(version).unwrap());
            }

            let error = resolve_all_with_http(
                &user_dirs,
                project.path(),
                &loading_configs(&[config]),
                LockMode::Normal,
                &http,
            )
            .expect_err("changed origin bytes must not be installed");

            let suffix = if revision.is_some() {
                " once the publisher has published a new build, or set `revision` to another branch or tag."
            } else {
                "."
            };
            assert_eq!(
                error,
                format!(
                    "SHA256 mismatch for registry provider 'awscc' ({source}@{version}). Expected registry shasum {expected}, got {actual}. The downloaded file was not installed. Re-run `carina init {}` in case the transfer was damaged. If it happens again, the artifact at the origin was replaced. A published version must not change. Do not use it; check with the provider's publisher. To move on, {remedy} `carina init --upgrade {}`{suffix}",
                    project.path().display(),
                    project.path().display(),
                )
            );
            assert!(http.was_requested("https://downloads.example.test/aws.wasm"));
            assert!(!http.was_requested(SIGNED_FIXTURE_BUNDLE_URL));
            let destination = cache_path_wasm(&project_dir, &source_key(source), version);
            assert!(!destination.exists());
            assert_empty_artifact_directory(destination.parent().unwrap());
            let lock = load_lock_file_for_test(&lock_path).unwrap().unwrap();
            let preserved = lock.find_by_source(source).unwrap();
            assert_eq!(preserved.sha256, expected);
            assert_eq!(preserved.kind, entry.kind);
        }
    }

    #[test]
    fn registry_revision_shasum_pin_mismatch_uses_revision_remedy() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let project_dir = ResolvedPath::new(project.path()).unwrap();
        let lock_path = provider_lock_path(project.path());
        let source = "carina-rs/aws";
        let version = SIGNED_FIXTURE_VERSION;
        let expected = sha256_bytes(b"pinned revision bytes");
        let actual = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let entry = LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::RegistryRevision {
                source: registry_source(source),
                revision: "main".into(),
                version: version.into(),
            },
            sha256: expected.clone(),
            registry: None,
        };
        let mut lock = LockFile::default();
        lock.upsert(entry.clone());
        lock.save(&lock_path).unwrap();
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);

        let error = resolve_all_with_http(
            &user_dirs,
            project.path(),
            &loading_configs(&[provider_config(source, Some("main"))]),
            LockMode::Normal,
            &http,
        )
        .expect_err("a registry revision must keep its published version's shasum pin");

        assert_eq!(
            error,
            format!(
                "provider 'awscc': registry shasum pin mismatch for {source}@{version}: lock has {expected}, registry returned {actual}. A published version must not change. Do not use it; check with the provider's publisher. To move on, run `carina init --upgrade {}` once the publisher has published a new build, or set `revision` to another branch or tag.",
                project.path().display(),
            )
        );
        assert!(!http.was_requested("https://downloads.example.test/aws.wasm"));
        assert!(!http.was_requested("/revisions/main/download"));
        assert!(!cache_path_wasm(&project_dir, &source_key(source), version).exists());
        let lock = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let preserved = lock.find_by_source(source).unwrap();
        assert_eq!(preserved.sha256, expected);
        assert_eq!(preserved.kind, entry.kind);
    }

    #[test]
    fn resolve_all_locked_saves_file_provider_lock_state() {
        let user_dirs = carina_core::TestUserDirs::new();
        let tmp = tempfile::tempdir().unwrap();
        let wasm_path = tmp.path().join("locked-file-provider.wasm");
        let wasm = b"locked file provider";
        fs::write(&wasm_path, wasm).unwrap();

        let source = format!("file://{}", wasm_path.display());
        let config = provider_config(&source, None);
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        )
        .unwrap();

        resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(&[config]),
            LockMode::Locked,
        )
        .unwrap();

        let lock = load_lock_file_for_test(&provider_lock_path(tmp.path()))
            .unwrap()
            .expect("a Locked run must still save non-revision lock state");
        let entry = lock.find_by_source(&source).unwrap();
        assert_eq!(
            entry.kind,
            LockEntryKind::File {
                source: test_file_source(&source)
            }
        );
        assert_eq!(entry.sha256, sha256_bytes(wasm));
    }

    #[test]
    fn resolve_all_locked_persists_new_registry_signer_pin_and_sequence_anchor() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let lock_path = provider_lock_path(project.path());
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "awscc".into(),
                kind: LockEntryKind::Version {
                    source: registry_source("carina-rs/aws"),
                    version: SIGNED_FIXTURE_VERSION.into(),
                    constraint: None,
                },
                sha256: sha256_bytes(SIGNED_FIXTURE_ARTIFACT),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Unestablished,
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: RegistrySignatureProtection::Required(SignerPinState::Unpinned),
                    transparency_log_present: false,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        lock.save(&lock_path).unwrap();

        resolve_all_with_http(
            &user_dirs,
            project.path(),
            &loading_configs(&[provider_config("carina-rs/aws", None)]),
            LockMode::Locked,
            &signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200),
        )
        .unwrap();

        let saved = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let registry = saved
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap();
        assert_eq!(
            registry.sequence_anchor,
            RegistrySequenceAnchor::Established(7)
        );
        let RegistrySignatureProtection::Required(SignerPinState::Current(pin)) =
            &registry.signature
        else {
            panic!("a locked resolve must persist the verified signer pin");
        };
        assert_eq!(pin.source.oidc_issuer, SIGNED_FIXTURE_ISSUER);
    }

    #[test]
    fn resolve_all_replaces_existing_file_provider_artifact() {
        let user_dirs = carina_core::TestUserDirs::new();
        let tmp = tempfile::tempdir().unwrap();
        let source_path = tmp.path().join("my-provider.wasm");
        fs::write(&source_path, b"first artifact").unwrap();
        let config = provider_config(&format!("file://{}", source_path.display()), None);
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        )
        .unwrap();

        let first = resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(std::slice::from_ref(&config)),
            LockMode::Normal,
        )
        .unwrap();
        let destination = first.get("awscc").unwrap().as_path().to_path_buf();

        fs::remove_file(&source_path).unwrap();
        fs::write(&source_path, b"second complete artifact").unwrap();
        let second = resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(&[config]),
            LockMode::Normal,
        )
        .unwrap();

        assert_eq!(second.get("awscc").unwrap().as_path(), destination);
        assert_eq!(fs::read(&destination).unwrap(), b"second complete artifact");
        let entries = fs::read_dir(destination.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec![destination]);
    }

    #[test]
    fn resolve_all_errors_on_missing_file_provider() {
        let user_dirs = carina_core::TestUserDirs::new();
        let tmp = tempfile::tempdir().unwrap();
        let providers = vec![ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "test".into(),
            source: Some("file:///nonexistent/path.wasm".parse().unwrap()),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
            attributes: Default::default(),
            default_tags: Default::default(),
        }];
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        )
        .unwrap();
        let err = resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(&providers),
            LockMode::Normal,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn non_wasm_file_provider_is_rejected_at_resolver_boundary() {
        let user_dirs = carina_core::TestUserDirs::new();
        let tmp = tempfile::tempdir().unwrap();
        let native_path = tmp.path().join("native-provider");
        fs::write(&native_path, b"native provider fixture").unwrap();
        let config = provider_config(&format!("file://{}", native_path.display()), None);
        let expected = "Provider 'awscc': native binaries are no longer supported. Use a .wasm component instead.";

        let direct_error = find_file_provider_source(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
            &config.loading_projection(),
        )
        .expect_err("a direct file lookup must reject native binaries");
        assert_eq!(direct_error, expected);

        let installed_error = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
            &config.loading_projection(),
        )
        .expect_err("an installed file lookup must reject native binaries");
        assert_eq!(installed_error.to_string(), expected);

        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        )
        .unwrap();
        let error = resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(std::slice::from_ref(&config)),
            LockMode::Normal,
        )
        .expect_err("file:// native binaries must be rejected by the resolver");

        assert_eq!(error.to_string(), expected);
        assert!(
            !provider_lock_path(tmp.path()).exists(),
            "a rejected artifact must not update the provider lock"
        );
    }

    #[derive(Clone)]
    enum FakeHttpAnswer {
        Response { status: u16, body: Vec<u8> },
        Redirect { status: u16, location: String },
    }

    #[derive(Default)]
    struct FakeRegistryHttp {
        responses: HashMap<String, FakeHttpAnswer>,
        downloads: HashMap<String, Vec<u8>>,
        requested: std::sync::Mutex<Vec<String>>,
    }

    impl FakeRegistryHttp {
        fn response(mut self, url: &str, status: u16, body: &[u8]) -> Self {
            self.responses.insert(
                url.to_string(),
                FakeHttpAnswer::Response {
                    status,
                    body: body.to_vec(),
                },
            );
            self
        }

        fn json(mut self, url: &str, body: &str) -> Self {
            self.responses.insert(
                url.to_string(),
                FakeHttpAnswer::Response {
                    status: 200,
                    body: body.as_bytes().to_vec(),
                },
            );
            self
        }

        fn bytes(mut self, url: &str, body: &[u8]) -> Self {
            self.responses.insert(
                url.to_string(),
                FakeHttpAnswer::Response {
                    status: 200,
                    body: body.to_vec(),
                },
            );
            self
        }

        fn redirect(mut self, url: &str, status: u16, location: &str) -> Self {
            assert!((300..400).contains(&status));
            self.responses.insert(
                url.to_string(),
                FakeHttpAnswer::Redirect {
                    status,
                    location: location.to_string(),
                },
            );
            self
        }

        fn downloadable_bytes(mut self, url: &str, body: &[u8]) -> Self {
            self.downloads.insert(url.to_string(), body.to_vec());
            self
        }

        fn was_requested(&self, needle: &str) -> bool {
            self.requested
                .lock()
                .unwrap()
                .iter()
                .any(|url| url.contains(needle))
        }

        fn request_count(&self, url: &str) -> usize {
            self.requested
                .lock()
                .unwrap()
                .iter()
                .filter(|requested| requested.as_str() == url)
                .count()
        }
    }

    impl RegistryHttp for FakeRegistryHttp {
        fn get(&self, request: RegistryHttpRequest<'_>) -> Result<HttpResponse, String> {
            let url = request.url();
            let follows_redirects = matches!(request, RegistryHttpRequest::Resource(_));
            let mut current_url = url.to_string();
            for _ in 0..=10 {
                self.requested.lock().unwrap().push(current_url.clone());
                match self.responses.get(&current_url).cloned() {
                    Some(FakeHttpAnswer::Response { status, body }) => {
                        return Ok(if (200..300).contains(&status) {
                            HttpResponse::Success { body }
                        } else {
                            HttpResponse::Failure { status }
                        });
                    }
                    Some(FakeHttpAnswer::Redirect { location, .. }) if follows_redirects => {
                        current_url = location;
                    }
                    Some(FakeHttpAnswer::Redirect { status, .. }) => {
                        return Ok(HttpResponse::Failure { status });
                    }
                    None => return Err(format!("unexpected test URL: {current_url}")),
                }
            }
            Err(format!("too many test redirects from {url}"))
        }

        fn download_into(
            &self,
            url: &RegistryResourceUrl,
            out: &mut StagedArtifact<'_>,
        ) -> Result<(), RegistryDownloadError> {
            let url = url.as_str();
            self.requested.lock().unwrap().push(url.to_string());
            let body = match self.downloads.get(url) {
                Some(body) => body,
                None => match self.responses.get(url) {
                    Some(FakeHttpAnswer::Response { status, body })
                        if (200..300).contains(status) =>
                    {
                        body
                    }
                    Some(FakeHttpAnswer::Response { status, .. })
                    | Some(FakeHttpAnswer::Redirect { status, .. }) => {
                        return Err(RegistryDownloadError::HttpStatus {
                            status: *status,
                            url: url.to_string(),
                        });
                    }
                    None => {
                        return Err(RegistryDownloadError::Transport(format!(
                            "unexpected test download URL: {url}"
                        )));
                    }
                },
            };
            out.write_all(body).map_err(|error| {
                RegistryDownloadError::LocalIo(format!("Failed to write downloaded file: {error}"))
            })?;
            Ok(())
        }
    }

    struct PartialFailingRegistryHttp {
        final_path: PathBuf,
    }

    impl RegistryHttp for PartialFailingRegistryHttp {
        fn get(&self, _request: RegistryHttpRequest<'_>) -> Result<HttpResponse, String> {
            unreachable!("the artifact path uses the streaming download seam")
        }

        fn download_into(
            &self,
            _url: &RegistryResourceUrl,
            out: &mut crate::install_lock::StagedArtifact<'_>,
        ) -> Result<(), RegistryDownloadError> {
            out.write_all(b"partial bytes").unwrap();
            assert!(
                !self.final_path.exists(),
                "download implementations must not make partial bytes visible at the final path"
            );
            Err(RegistryDownloadError::Transport(
                "injected interrupted download".into(),
            ))
        }
    }

    struct WrongHashRegistryHttp;

    impl RegistryHttp for WrongHashRegistryHttp {
        fn get(&self, _request: RegistryHttpRequest<'_>) -> Result<HttpResponse, String> {
            unreachable!("the artifact path uses the streaming download seam")
        }

        fn download_into(
            &self,
            _url: &RegistryResourceUrl,
            out: &mut crate::install_lock::StagedArtifact<'_>,
        ) -> Result<(), RegistryDownloadError> {
            out.write_all(b"wrong bytes").unwrap();
            Ok(())
        }
    }

    fn assert_empty_artifact_directory(path: &Path) {
        let entries = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert!(
            entries.is_empty(),
            "temporary artifacts remain: {entries:?}"
        );
    }

    #[test]
    fn interrupted_registry_download_never_exposes_partial_final_artifact() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let guard = crate::ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let source = source_key("carina-rs/aws");
        let final_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            "1.0.0",
        );
        let download_url =
            parse_registry_resource_url("https://downloads.example.test/aws.wasm", "test URL")
                .unwrap();
        let http = PartialFailingRegistryHttp {
            final_path: final_path.as_path().to_path_buf(),
        };

        let error = obtain_registry_artifact(
            RegistryArtifactRequest {
                user_dirs: &user_dirs,
                install_lock: &guard,
                source: &source,
                version: "1.0.0",
                download_url: &download_url,
                expected_shasum: &sha256_bytes(b"complete bytes"),
                context: "test registry artifact",
                intent: PublishedVersionIntent::Version,
            },
            &http,
        )
        .expect_err("the injected transport failure must be returned");

        assert!(matches!(error, RegistryArtifactError::Unavailable(_)));
        assert!(!final_path.exists());
        assert_empty_artifact_directory(final_path.parent().unwrap());
    }

    #[test]
    fn registry_hash_mismatch_leaves_no_final_artifact_or_temp_residue() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let guard = crate::ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let source = source_key("carina-rs/aws");
        let final_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            "1.0.0",
        );
        let download_url =
            parse_registry_resource_url("https://downloads.example.test/aws.wasm", "test URL")
                .unwrap();

        let error = obtain_registry_artifact(
            RegistryArtifactRequest {
                user_dirs: &user_dirs,
                install_lock: &guard,
                source: &source,
                version: "1.0.0",
                download_url: &download_url,
                expected_shasum: &sha256_bytes(b"expected bytes"),
                context: "test registry artifact",
                intent: PublishedVersionIntent::Version,
            },
            &WrongHashRegistryHttp,
        )
        .expect_err("the wrong hash must be rejected");

        assert!(matches!(error, RegistryArtifactError::Invalid(_)));
        assert!(!final_path.exists());
        assert_empty_artifact_directory(final_path.parent().unwrap());
    }

    #[test]
    fn wasm_download_failure_does_not_request_native_tarball() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let source = "github.com/carina-test-only/provider";
        let version = "1.2.3";
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default();
        let github = GithubApi::new(&github_http, None);
        let mut lock_file = LockFile::default();

        let error = resolve_github_provider_with_client(
            &user_dirs,
            dir.path(),
            source,
            version,
            "test",
            &mut lock_file,
            &github,
        )
        .expect_err("a failed WASM download must be returned directly");

        assert!(error.contains(&asset_url), "{error}");
        assert_eq!(github_http.requests().len(), 1);
        assert!(
            github_http
                .requests()
                .iter()
                .all(|request| !request.url().contains(".tar.gz")),
            "the resolver must not request a native tarball after a WASM failure"
        );
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        format!("{:x}", hasher.finalize())
    }

    fn snapshot_tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        snapshot_tree_with_exclusion(root, None)
    }

    fn snapshot_tree_with_exclusion(
        root: &Path,
        excluded_subtree: Option<&Path>,
    ) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        fn visit(
            root: &Path,
            current: &Path,
            excluded_subtree: Option<&Path>,
            snapshot: &mut Vec<(PathBuf, Option<Vec<u8>>)>,
        ) {
            let mut entries = fs::read_dir(current)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect::<Vec<_>>();
            entries.sort();
            for path in entries {
                if excluded_subtree == Some(path.as_path()) {
                    continue;
                }
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if path.is_dir() {
                    snapshot.push((relative, None));
                    visit(root, &path, excluded_subtree, snapshot);
                } else {
                    snapshot.push((relative, Some(fs::read(&path).unwrap())));
                }
            }
        }

        let mut snapshot = Vec::new();
        visit(root, root, excluded_subtree, &mut snapshot);
        snapshot
    }

    fn registry_http(download_body: &[u8], shasum: &str) -> FakeRegistryHttp {
        FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
                &format!(
                    r#"{{
                        "protocols":["1"],
                        "filename":"carina-provider-aws-v0.5.0.wasm",
                        "download_url":"https://downloads.example.test/aws.wasm",
                        "shasum":"{shasum}",
                        "shasum_authored_by":"registry"
                    }}"#
                ),
            )
            .bytes("https://downloads.example.test/aws.wasm", download_body)
            .downloadable_bytes("https://downloads.example.test/aws.wasm", download_body)
    }

    fn registry_http_with_discovery(
        discovery_document: &str,
        api_base_url: &str,
    ) -> FakeRegistryHttp {
        const ARTIFACT: &[u8] = b"discovery pin regression fixture";

        let shasum = sha256_bytes(ARTIFACT);
        let versions_url = join_registry_url(api_base_url, "/carina-rs/aws/versions");
        let download_url = join_registry_url(api_base_url, "/carina-rs/aws/0.5.0/download");
        FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                discovery_document,
            )
            .json(
                &versions_url,
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
            )
            .json(
                &download_url,
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/discovery-pin.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .bytes("https://downloads.example.test/discovery-pin.wasm", ARTIFACT)
            .downloadable_bytes(
                "https://downloads.example.test/discovery-pin.wasm",
                ARTIFACT,
            )
    }

    fn signed_registry_http(bundle: &[u8], bundle_status: u16) -> FakeRegistryHttp {
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1","protocols":["1"]}]}"#,
            )
            .json(
                SIGNED_FIXTURE_DOWNLOAD_URL,
                &format!(
                    r#"{{
                        "protocols":["1"],
                        "filename":"carina-provider-aws-v0.0.0-main.1.wasm",
                        "download_url":"https://downloads.example.test/aws.wasm",
                        "shasum":"{shasum}",
                        "shasum_authored_by":"registry",
                        "signature":{{
                            "type":"sigstore-bundle",
                            "certificate_identity":"{SIGNED_FIXTURE_IDENTITY}",
                            "certificate_oidc_issuer":"{SIGNED_FIXTURE_ISSUER}",
                            "bundle_url":"{SIGNED_FIXTURE_BUNDLE_URL}"
                        }}
                    }}"#
                ),
            )
            .response(SIGNED_FIXTURE_BUNDLE_URL, bundle_status, bundle)
            .downloadable_bytes(
                "https://downloads.example.test/aws.wasm",
                SIGNED_FIXTURE_ARTIFACT,
            )
    }

    fn registry_http_with_listing(
        download_body: &[u8],
        shasum: &str,
        listing: &str,
    ) -> FakeRegistryHttp {
        registry_http(download_body, shasum).json(REGISTRY_VERSIONS_URL, listing)
    }

    fn saved_lock_contents(base_dir: &Path) -> String {
        fs::read_to_string(base_dir.join("carina-providers.lock"))
            .expect("an accepted registry ratchet must already be durable")
    }

    fn saved_registry_ratchets(base_dir: &Path) -> RegistryRatchets {
        let lock_path = base_dir.join("carina-providers.lock");
        load_lock_file_for_test(&lock_path)
            .unwrap()
            .unwrap_or_default()
            .known_registry_ratchets("carina-rs/aws")
            .unwrap()
    }

    fn saved_registry_sequence_anchor(base_dir: &Path) -> Option<RegistrySequenceAnchor> {
        let lock_path = base_dir.join("carina-providers.lock");
        load_lock_file_for_test(&lock_path)
            .unwrap()
            .unwrap_or_default()
            .registry_sequence_anchor("carina-rs/aws")
    }

    #[test]
    fn registry_ratchet_storage_successful_resolve_has_single_location() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);

        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200),
        )
        .unwrap();

        let lock_contents = saved_lock_contents(dir.path());
        assert!(
            lock_contents.contains("[provider.registry]"),
            "{lock_contents}"
        );
        assert_eq!(
            lock_contents.matches("sequence = 7").count(),
            1,
            "registry ratchets must be stored exactly once: {lock_contents}"
        );
        assert!(
            !lock_contents.contains("[unpinned_registry_ratchets.\"carina-rs/aws\"]"),
            "a pinned provider must not retain a shadow ratchet entry: {lock_contents}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn resolve_all_verifies_signed_provider_inside_current_thread_runtime() {
        assert_resolve_all_verifies_signed_provider_inside_tokio_runtime();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_all_verifies_signed_provider_inside_multi_thread_runtime() {
        assert_resolve_all_verifies_signed_provider_inside_tokio_runtime();
    }

    fn assert_resolve_all_verifies_signed_provider_inside_tokio_runtime() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);

        let resolved = resolve_all_with_http(
            &user_dirs,
            dir.path(),
            &loading_configs(&[config]),
            LockMode::Normal,
            &http,
        )
        .expect("signed provider resolution should succeed inside a Tokio runtime");

        assert_eq!(
            fs::read(resolved.get("awscc").unwrap().as_path()).unwrap(),
            SIGNED_FIXTURE_ARTIFACT
        );
        let lock_contents = saved_lock_contents(dir.path());
        assert!(lock_contents.contains("[[provider]]"), "{lock_contents}");
        assert!(
            lock_contents.contains(&format!("source_oidc_issuer = {SIGNED_FIXTURE_ISSUER:?}")),
            "{lock_contents}"
        );
    }

    #[test]
    fn deleting_registry_entry_drops_the_security_baseline() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200),
        )
        .unwrap();

        let lock_path = dir.path().join("carina-providers.lock");
        let pinned = fs::read_to_string(&lock_path).unwrap();
        let provider_start = pinned
            .find("[[provider]]")
            .expect("the successful resolve must pin a provider entry");
        let retained_top_level = pinned
            .find("[unpinned_registry_ratchets.")
            .map(|start| &pinned[start..])
            .unwrap_or("");
        let edited = format!("{}{}", &pinned[..provider_start], retained_top_level);
        assert!(!edited.contains("[[provider]]"), "{edited}");
        fs::write(&lock_path, edited).unwrap();

        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let unsigned_http = registry_http_with_listing(
            SIGNED_FIXTURE_ARTIFACT,
            &shasum,
            r#"{"sequence":10000000,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let path = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &unsigned_http,
        )
        .expect("manual entry deletion demonstrates why recovery must preserve ratchets");

        assert_eq!(fs::read(path.as_path()).unwrap(), SIGNED_FIXTURE_ARTIFACT);
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(10_000_000))
        );
    }

    #[test]
    fn registry_security_honest_high_sequence_first_contact_is_accepted() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"honest high-sequence artifact";
        let shasum = sha256_bytes(ARTIFACT);

        for sequence in [1_000_000_u64, 10_000_000] {
            let dir = tempfile::tempdir().unwrap();
            let listing = format!(
                r#"{{"sequence":{sequence},"versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
            );
            let http = registry_http_with_listing(ARTIFACT, &shasum, &listing);

            let path = resolve_single_config_with_http(
                &user_dirs,
                dir.path(),
                &provider_config("carina-rs/aws", None).loading_projection(),
                &http,
            )
            .unwrap_or_else(|error| {
                panic!("honest first contact at sequence {sequence} was refused: {error}")
            });

            assert_eq!(fs::read(path.as_path()).unwrap(), ARTIFACT);
            assert_eq!(
                saved_registry_sequence_anchor(dir.path()),
                Some(RegistrySequenceAnchor::Established(sequence))
            );
        }
    }

    #[test]
    fn registry_security_established_zero_sequence_is_not_first_contact() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"established zero-sequence artifact";
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let shasum = sha256_bytes(ARTIFACT);
        let baseline_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":0,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(0))
        );

        let hostile_sequence = MAX_SEQUENCE_FAST_FORWARD + 1;
        let listing = format!(
            r#"{{"sequence":{hostile_sequence},"versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
        );
        let hostile_http = registry_http_with_listing(ARTIFACT, &shasum, &listing);
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &hostile_http,
        )
        .unwrap_err();

        assert!(error.contains("sequence fast-forward"), "{error}");
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(0)
        );
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(0))
        );
    }

    #[test]
    fn registry_security_failed_first_contact_sequence_is_not_an_anchor() {
        const CHILD_ENV: &str = "CARINA_TEST_FAILED_FIRST_CONTACT_SEQUENCE_NOTICE";
        const TEST_NAME: &str = "provider_resolver::tests::registry_security_failed_first_contact_sequence_is_not_an_anchor";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([TEST_NAME, "--exact", "--nocapture"])
                .env(CHILD_ENV, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "child test failed: {output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            let notice = "carina: established registry sequence anchor for carina-rs/aws: 42";
            assert_eq!(
                stderr.matches(notice).count(),
                1,
                "the failed resolution must not emit an additional notice: {stderr}"
            );
            return;
        }

        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"honest first-contact artifact";
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let hostile_sequence = i64::MAX as u64;
        let hostile_listing = format!(
            r#"{{"sequence":{hostile_sequence},"versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
        );
        let hostile_http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(REGISTRY_VERSIONS_URL, &hostile_listing);

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &hostile_http,
        )
        .unwrap_err();
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(hostile_sequence),
            "the accepted listing observation must survive its downstream failure"
        );
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            None,
            "a failed first contact must not establish a rollback anchor"
        );
        assert!(error.contains("unexpected test URL"), "{error}");
        assert!(hostile_http.was_requested("/0.5.0/download"));

        let shasum = sha256_bytes(ARTIFACT);
        let honest_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":42,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let path = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &honest_http,
        )
        .expect("an unpinned observation must not become a rollback floor");
        assert_eq!(fs::read(path.as_path()).unwrap(), ARTIFACT);
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(42))
        );
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(hostile_sequence),
            "successful recovery must not erase the durable failed observation"
        );
    }

    #[test]
    fn failed_sequence_less_first_contact_remains_first_contact_for_notice() {
        const CHILD_ENV: &str = "CARINA_TEST_FAILED_SEQUENCE_LESS_FIRST_CONTACT_NOTICE";
        const TEST_NAME: &str = "provider_resolver::tests::failed_sequence_less_first_contact_remains_first_contact_for_notice";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([TEST_NAME, "--exact", "--nocapture"])
                .env(CHILD_ENV, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "child test failed: {output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            let notice = "carina: registry listing for carina-rs/aws has no sequence; no reference point established";
            assert_eq!(
                stderr.matches(notice).count(),
                1,
                "the later successful first pin must announce exactly once: {stderr}"
            );
            return;
        }

        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"sequence-less first-contact artifact";
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let listing = r#"{"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#;
        let failed_http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(REGISTRY_VERSIONS_URL, listing);

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &failed_http,
        )
        .unwrap_err();
        assert!(error.contains("unexpected test URL"), "{error}");
        assert_eq!(failed_http.request_count(REGISTRY_VERSIONS_URL), 2);
        assert!(saved_registry_ratchets(dir.path()).valid_until_present);

        let shasum = sha256_bytes(ARTIFACT);
        let successful_http = registry_http_with_listing(ARTIFACT, &shasum, listing);
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &successful_http,
        )
        .unwrap();
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &successful_http,
        )
        .unwrap();
    }

    #[test]
    fn registry_security_failed_resolution_after_rebootstrap_keeps_reset_pending() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"failed post-rebootstrap artifact";
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let config = provider_config("carina-rs/aws", None);
        let shasum = sha256_bytes(ARTIFACT);
        let baseline_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":7,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();

        let mut lock = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        lock.prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        lock.save(&lock_path).unwrap();
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::ResetPending)
        );

        let failed_http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                REGISTRY_VERSIONS_URL,
                r#"{"sequence":11,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
            );
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &failed_http,
        )
        .unwrap_err();

        assert!(error.contains("unexpected test URL"), "{error}");
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(11)
        );
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::ResetPending),
            "a failed resolution must not consume the re-bootstrap marker"
        );
    }

    #[test]
    fn registry_security_sequence_ceiling_cannot_walk_by_maximum_steps() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"sequence ceiling walk artifact";
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let shasum = sha256_bytes(ARTIFACT);
        let baseline_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":10,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();

        let accepted_sequence = 10 + MAX_SEQUENCE_FAST_FORWARD;
        let accepted_listing = format!(
            r#"{{"sequence":{accepted_sequence},"versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
        );
        let hostile_shasum = sha256_bytes(b"hostile accepted observation");
        let accepted_http =
            registry_http_with_listing(ARTIFACT, &hostile_shasum, &accepted_listing);
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &accepted_http,
        )
        .unwrap_err();
        assert!(error.contains("shasum pin mismatch"), "{error}");

        for attempt in 1..=4 {
            let sequence = accepted_sequence + attempt;
            let listing = format!(
                r#"{{"sequence":{sequence},"versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
            );
            let hostile_http = registry_http_with_listing(ARTIFACT, &hostile_shasum, &listing);

            let error = resolve_single_config_with_http(
                &user_dirs,
                dir.path(),
                &config.loading_projection(),
                &hostile_http,
            )
            .unwrap_err();
            assert!(
                error.contains("sequence fast-forward"),
                "attempt {attempt}: {error}"
            );
            assert!(!hostile_http.was_requested("/0.5.0/download"));
            assert_eq!(
                saved_registry_ratchets(dir.path()).sequence.value(),
                Some(accepted_sequence),
                "attempt {attempt} advanced the recorded observation"
            );
            assert_eq!(
                saved_registry_sequence_anchor(dir.path()),
                Some(RegistrySequenceAnchor::Established(10)),
                "attempt {attempt} moved the established anchor"
            );
        }
    }

    #[test]
    fn registry_security_sequence_ceiling_is_cumulative_between_successful_resolves() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"cumulative sequence ceiling artifact";
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let shasum = sha256_bytes(ARTIFACT);
        let baseline_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":10,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();

        let accepted_sequence = 10 + MAX_SEQUENCE_FAST_FORWARD;
        let first_listing = format!(
            r#"{{"sequence":{accepted_sequence},"versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
        );
        let hostile_shasum = sha256_bytes(b"hostile cumulative shasum");
        let first_http = registry_http_with_listing(ARTIFACT, &hostile_shasum, &first_listing);
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &first_http,
        )
        .unwrap_err();
        assert!(error.contains("shasum pin mismatch"), "{error}");
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(accepted_sequence),
            "an accepted listing observation must survive its downstream failure"
        );
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(10)),
            "a downstream failure must not advance the established anchor"
        );

        let walked_sequence = accepted_sequence + 1;
        let second_listing = format!(
            r#"{{"sequence":{walked_sequence},"versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
        );
        let second_http = registry_http_with_listing(ARTIFACT, &hostile_shasum, &second_listing);
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &second_http,
        )
        .unwrap_err();
        assert!(error.contains("sequence fast-forward"), "{error}");
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(accepted_sequence),
            "failed resolves must not move the cumulative ceiling"
        );
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(10))
        );
    }

    #[test]
    fn registry_ratchet_sequence_survives_downstream_shasum_failure() {
        let user_dirs = carina_core::TestUserDirs::new();
        const EXPECTED_ARTIFACT: &[u8] = b"expected sequence-ratchet artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(EXPECTED_ARTIFACT);
        let config = provider_config("carina-rs/aws", None);
        let baseline_http = registry_http_with_listing(
            EXPECTED_ARTIFACT,
            &shasum,
            r#"{"sequence":100,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let cached_path = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();
        fs::remove_file(cached_path.as_path()).unwrap();

        let failed_http = registry_http_with_listing(
            b"tampered sequence-ratchet artifact",
            &shasum,
            r#"{"sequence":101,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &failed_http,
        )
        .unwrap_err();
        assert!(error.contains("SHA256 mismatch"), "{error}");
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(101),
            "the accepted sequence observation must reach disk before the shasum check"
        );
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(100)),
            "the failed resolve must not advance the established anchor"
        );

        let rollback_http = registry_http_with_listing(
            EXPECTED_ARTIFACT,
            &shasum,
            r#"{"sequence":99,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &rollback_http,
        )
        .unwrap_err();

        assert!(error.contains("sequence rollback"), "{error}");
        assert!(error.contains("previous 100, got 99"), "{error}");
        assert!(!rollback_http.was_requested("/0.5.0/download"));
    }

    #[test]
    fn registry_ratchet_sequence_survives_signature_bundle_failure() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let baseline_http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            REGISTRY_VERSIONS_URL,
            r#"{"sequence":100,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();

        let failed_http = signed_registry_http(b"bundle unavailable", 503).json(
            REGISTRY_VERSIONS_URL,
            r#"{"sequence":101,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1","protocols":["1"]}]}"#,
        );

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &failed_http,
        )
        .unwrap_err();
        assert!(error.contains("HTTP 503"), "{error}");
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(101),
            "the accepted sequence observation must reach disk before the bundle fetch"
        );
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            Some(RegistrySequenceAnchor::Established(100)),
            "the bundle failure must not advance the established anchor"
        );

        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let rollback_http = registry_http_with_listing(
            SIGNED_FIXTURE_ARTIFACT,
            &shasum,
            r#"{"sequence":99,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &rollback_http,
        )
        .unwrap_err();

        assert!(error.contains("sequence rollback"), "{error}");
        assert!(error.contains("previous 100, got 99"), "{error}");
    }

    #[test]
    fn registry_ratchet_refused_sequence_is_not_persisted() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"sequence refusal artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let config = provider_config("carina-rs/aws", None);
        let baseline_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":100,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();

        let hostile_sequence = 100 + MAX_SEQUENCE_FAST_FORWARD + 1;
        let hostile_listing = format!(
            r#"{{"sequence":{hostile_sequence},"valid_until":"2999-01-01T00:00:00Z","versions":[{{"version":"0.5.0","protocols":["1"]}}]}}"#
        );
        let hostile_http = registry_http_with_listing(ARTIFACT, &shasum, &hostile_listing);
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &hostile_http,
        )
        .unwrap_err();
        assert!(error.contains("sequence fast-forward"), "{error}");

        let lock_path = dir.path().join("carina-providers.lock");
        let lock_file = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let registry = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap();
        assert_eq!(registry.sequence.value(), Some(100));

        let legitimate_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":101,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &legitimate_http,
        )
        .unwrap();
        let lock_file = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let registry = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap();
        assert_eq!(registry.sequence.value(), Some(101));
    }

    #[test]
    fn registry_security_rejected_listing_persists_no_observations() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"atomic listing-ratchet artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let config = provider_config("carina-rs/aws", None);
        let baseline_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":100,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();

        let rollback_with_valid_until = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":5,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &rollback_with_valid_until,
        )
        .unwrap_err();
        assert!(error.contains("sequence rollback"), "{error}");

        let lock_path = dir.path().join("carina-providers.lock");
        let lock_file = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let registry = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap();
        assert_eq!(registry.sequence.value(), Some(100));
        assert!(
            !registry.valid_until_present,
            "a listing rejected for rollback must not promote another observation"
        );

        let accepted_sequence_missing_valid_until = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":101,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &accepted_sequence_missing_valid_until,
        )
        .expect("the rejected listing must not install valid_until presence");

        let lock_file = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let registry = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap();
        assert_eq!(
            registry.sequence.value(),
            Some(101),
            "the later fully valid listing must establish the next sequence"
        );
        assert!(!registry.valid_until_present);
    }

    #[test]
    fn registry_ratchet_valid_until_presence_survives_failed_resolve() {
        let user_dirs = carina_core::TestUserDirs::new();
        const EXPECTED_ARTIFACT: &[u8] = b"expected valid-until artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(EXPECTED_ARTIFACT);
        let initial_http = registry_http_with_listing(
            b"tampered valid-until artifact",
            &shasum,
            r#"{"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &provider_config("carina-rs/aws", None).loading_projection(),
            &initial_http,
        )
        .unwrap_err();
        assert!(error.contains("SHA256 mismatch"), "{error}");
        assert!(
            saved_lock_contents(dir.path()).contains("valid_until_present = true"),
            "valid_until presence must be durable before the shasum check"
        );

        let missing_http = registry_http_with_listing(
            EXPECTED_ARTIFACT,
            &shasum,
            r#"{"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &provider_config("carina-rs/aws", None).loading_projection(),
            &missing_http,
        )
        .unwrap_err();
        assert!(error.contains("valid_until field disappeared"), "{error}");
        assert!(
            saved_lock_contents(dir.path()).contains("valid_until_present = true"),
            "a missing field must not demote the durable presence ratchet"
        );
    }

    #[test]
    fn registry_ratchet_malformed_valid_until_is_not_recorded() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"malformed valid-until artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let malformed_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"valid_until":"not-a-timestamp","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &provider_config("carina-rs/aws", None).loading_projection(),
            &malformed_http,
        )
        .unwrap_err();
        assert!(
            error.contains("Invalid registry valid_until timestamp"),
            "{error}"
        );

        let lock_path = dir.path().join("carina-providers.lock");
        let lock_file = load_lock_file_for_test(&lock_path)
            .unwrap()
            .unwrap_or_default();
        let ratchets = lock_file.known_registry_ratchets("carina-rs/aws").unwrap();
        assert!(
            !ratchets.valid_until_present,
            "a malformed timestamp is not an accepted presence observation"
        );
    }

    #[test]
    fn registry_malformed_valid_until_does_not_poison_next_listing() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"valid-until recovery artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let config = provider_config("carina-rs/aws", None);
        let malformed_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"valid_until":"not-a-timestamp","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &malformed_http,
        )
        .unwrap_err();
        assert!(
            error.contains("Invalid registry valid_until timestamp"),
            "{error}"
        );

        let honest_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let path = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &honest_http,
        )
        .expect("the malformed timestamp must not poison the next listing");
        assert_eq!(fs::read(path.as_path()).unwrap(), ARTIFACT);
    }

    #[test]
    fn registry_security_expired_valid_until_is_not_recorded() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"expired valid-until artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let expired_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"valid_until":"2000-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &provider_config("carina-rs/aws", None).loading_projection(),
            &expired_http,
        )
        .unwrap_err();
        assert!(error.contains("valid_until is expired"), "{error}");
        assert!(
            !saved_registry_ratchets(dir.path()).valid_until_present,
            "an expired listing must not install valid_until presence"
        );

        let honest_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &provider_config("carina-rs/aws", None).loading_projection(),
            &honest_http,
        )
        .expect("the expired listing must not poison an honest listing without valid_until");
    }

    #[test]
    fn registry_ratchet_transparency_log_presence_survives_failed_resolve() {
        let user_dirs = carina_core::TestUserDirs::new();
        const EXPECTED_ARTIFACT: &[u8] = b"expected transparency-log artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(EXPECTED_ARTIFACT);
        let download = format!(
            r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","transparency_log":{{"observed":true}}}}"#
        );
        let initial_http = registry_http_with_listing(
            b"tampered transparency-log artifact",
            &shasum,
            r#"{"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        )
        .json(REGISTRY_DOWNLOAD_URL, &download);

        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &provider_config("carina-rs/aws", None).loading_projection(),
            &initial_http,
        )
        .unwrap_err();
        assert!(error.contains("SHA256 mismatch"), "{error}");
        assert!(
            saved_lock_contents(dir.path()).contains("transparency_log_present = true"),
            "transparency-log presence must be durable before the shasum check"
        );

        let missing_http = registry_http_with_listing(
            EXPECTED_ARTIFACT,
            &shasum,
            r#"{"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &provider_config("carina-rs/aws", None).loading_projection(),
            &missing_http,
        )
        .unwrap_err();
        assert!(
            error.contains("transparency_log field disappeared"),
            "{error}"
        );
        assert!(
            saved_lock_contents(dir.path()).contains("transparency_log_present = true"),
            "a missing field must not demote the durable presence ratchet"
        );
    }

    #[test]
    fn registry_security_rejected_download_pin_does_not_promote_transparency_log() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"transparency-log validation artifact";
        let dir = tempfile::tempdir().unwrap();
        let config = provider_config("carina-rs/aws", None);
        let shasum = sha256_bytes(ARTIFACT);
        let baseline_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":10,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &baseline_http,
        )
        .unwrap();

        let hostile_shasum = sha256_bytes(b"hostile transparency-log shasum");
        let hostile_download = format!(
            r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{hostile_shasum}","transparency_log":{{"attacker":true}}}}"#
        );
        let hostile_http = registry_http_with_listing(
            ARTIFACT,
            &hostile_shasum,
            r#"{"sequence":11,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        )
        .json(REGISTRY_DOWNLOAD_URL, &hostile_download);
        let error = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &hostile_http,
        )
        .unwrap_err();
        assert!(error.contains("shasum pin mismatch"), "{error}");
        let ratchets = saved_registry_ratchets(dir.path());
        assert_eq!(ratchets.sequence.value(), Some(11));
        assert!(
            !ratchets.transparency_log_present,
            "a download response rejected by lock-pin validation must not promote presence"
        );

        let honest_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":11,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let path = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &honest_http,
        )
        .expect("the rejected download response must not poison the honest registry");
        assert_eq!(fs::read(path.as_path()).unwrap(), ARTIFACT);
    }

    #[test]
    fn registry_ratchet_verified_signature_is_durable_without_caller_save() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let mut lock_file = LockFile::default();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200),
        )
        .unwrap();

        let lock_contents = saved_lock_contents(dir.path());
        assert!(
            lock_contents.contains("signature_state = \"required_current\""),
            "{lock_contents}"
        );
        drop(lock_file);

        let lock_path = dir.path().join("carina-providers.lock");
        let mut reloaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let unsigned_http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}"}}"#
            ),
        );
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut reloaded,
            &unsigned_http,
        )
        .unwrap_err();

        assert!(error.contains("signature"), "{error}");
        assert!(error.contains("signatures as required"), "{error}");
    }

    #[test]
    fn registry_sequence_observation_is_durable_from_version_selection_entry_point() {
        const ARTIFACT: &[u8] = b"version-selection ratchet artifact";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let source = registry_source("carina-rs/aws");
        let config = provider_config("carina-rs/aws", None);
        let lock_path = dir.path().join("carina-providers.lock");
        let mut lock_file = LockFile::default();
        let initial_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":100,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );

        let selected = resolve_registry_version_with_http(
            dir.path(),
            &source,
            &source_key("carina-rs/aws"),
            &config.name,
            config.version.as_ref(),
            &mut lock_file,
            &initial_http,
        )
        .unwrap();
        assert_eq!(selected, "0.5.0");
        drop(lock_file);
        assert!(saved_lock_contents(dir.path()).contains("sequence = 100"));
        assert_eq!(
            saved_registry_sequence_anchor(dir.path()),
            None,
            "version selection alone must not establish an anti-rollback anchor"
        );

        let mut reloaded = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let rollback_http = registry_http_with_listing(
            ARTIFACT,
            &shasum,
            r#"{"sequence":5,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let selected = resolve_registry_version_with_http(
            dir.path(),
            &source,
            &source_key("carina-rs/aws"),
            &config.name,
            config.version.as_ref(),
            &mut reloaded,
            &rollback_http,
        )
        .expect("an unpinned observation must not become a rollback floor");

        assert_eq!(selected, "0.5.0");
        assert_eq!(
            saved_registry_ratchets(dir.path()).sequence.value(),
            Some(100),
            "the lower accepted observation must not erase the durable maximum"
        );
        assert_eq!(saved_registry_sequence_anchor(dir.path()), None);
    }

    #[test]
    fn registry_source_warns_but_resolves_lock_pinned_yanked_version() {
        let user_dirs = carina_core::TestUserDirs::new();
        const CHILD_ENV: &str = "CARINA_TEST_YANKED_LOCK_PIN_WARNING";
        const TEST_NAME: &str = "provider_resolver::tests::registry_source_warns_but_resolves_lock_pinned_yanked_version";
        const ARTIFACT: &[u8] = b"lock-pinned yanked provider";

        if std::env::var_os(CHILD_ENV).is_some() {
            let dir = tempfile::tempdir().unwrap();
            let shasum = sha256_bytes(ARTIFACT);
            let mut lock_file = LockFile::default();
            lock_file.upsert(LockEntry {
                name: "awscc".into(),
                kind: LockEntryKind::Version {
                    source: registry_source("carina-rs/aws"),
                    version: "0.5.0".into(),
                    constraint: None,
                },
                sha256: shasum.clone(),
                registry: None,
            });
            lock_file
                .save(&dir.path().join("carina-providers.lock"))
                .unwrap();
            let versions_url = "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions";
            let http = registry_http(ARTIFACT, &shasum).json(
                versions_url,
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"],"yanked":true}]}"#,
            );

            let path = resolve_single_config_with_http(
                &user_dirs,
                dir.path(),
                &provider_config("carina-rs/aws", None).loading_projection(),
                &http,
            )
            .unwrap();

            assert_eq!(fs::read(path.as_path()).unwrap(), ARTIFACT);
            assert_eq!(
                http.request_count(versions_url),
                1,
                "lock reuse must not fetch the listing before the pinned provider path"
            );
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([TEST_NAME, "--exact", "--nocapture"])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "child test failed: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("warning"), "{stderr}");
        assert!(stderr.contains("carina-rs/aws@0.5.0"), "{stderr}");
        assert!(stderr.contains("yanked"), "{stderr}");
        assert!(stderr.contains("carina-providers.lock"), "{stderr}");
    }

    #[test]
    fn registry_source_refuses_to_newly_pin_exact_yanked_version() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"new yanked provider pin";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let http = registry_http(ARTIFACT, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
            r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"],"yanked":true}]}"#,
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("0.5.0"), "{error}");
        assert!(error.contains("yanked"), "{error}");
        assert!(lock_file.find_by_source("carina-rs/aws").is_none());
        assert!(!http.was_requested("https://downloads.example.test/aws.wasm"));
    }

    #[test]
    fn registry_yank_ratchet_survives_a_refused_resolve() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"strip after refusal";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let versions_url = "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions";
        let download_040 = format!(
            r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#
        );

        let mut lock_round1 = LockFile::default();
        let yanked_http = registry_http(ARTIFACT, &shasum)
            .json(
                versions_url,
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.4.0","protocols":["1"],"yanked":true}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.4.0/download",
                &download_040,
            );
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.4.0",
            "aws",
            &mut lock_round1,
            &yanked_http,
        )
        .unwrap_err();
        assert!(error.contains("yanked"), "round 1 should refuse: {error}");

        let lock_path = dir.path().join("carina-providers.lock");
        let mut lock_round2 = load_lock_file_for_test(&lock_path)
            .unwrap()
            .unwrap_or_default();
        let stripped_http = registry_http(ARTIFACT, &shasum)
            .json(
                versions_url,
                r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.4.0","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.4.0/download",
                &download_040,
            );
        let result = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.4.0",
            "aws",
            &mut lock_round2,
            &stripped_http,
        );

        assert!(
            result.is_err(),
            "yank ratchet was lost: withdrawn 0.4.0 pinned after stripped retry"
        );
    }

    #[test]
    fn registry_source_records_yanks_stickily_per_version() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"sticky yank registry provider";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let versions_url = "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions";
        let mut lock_file = LockFile::default();
        let first_http = registry_http(ARTIFACT, &shasum).json(
            versions_url,
            r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.4.0","protocols":["1"],"yanked":true}]}"#,
        );

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &first_http,
        )
        .unwrap();

        let recorded = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap()
            .yanked_versions();
        assert!(recorded.contains("0.4.0"));
        assert!(!recorded.contains("0.5.0"));

        let second_http = registry_http(ARTIFACT, &shasum).json(
            versions_url,
            r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.4.0","protocols":["1"],"yanked":true},{"version":"0.3.0","protocols":["1"],"yanked":true}]}"#,
        );
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &second_http,
        )
        .unwrap();

        let lock_path = dir.path().join("carina-providers.lock");
        lock_file.save(&lock_path).unwrap();
        let mut lock_file = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        let recorded = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap()
            .yanked_versions();
        assert!(recorded.contains("0.4.0"));
        assert!(recorded.contains("0.3.0"));

        let stripped_http = registry_http(ARTIFACT, &shasum).json(
            versions_url,
            r#"{"sequence":9,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.4.0","protocols":["1"]},{"version":"0.3.0","protocols":["1"],"yanked":true}]}"#,
        );
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &stripped_http,
        )
        .unwrap_err();

        assert!(error.contains("0.4.0"), "{error}");
        assert!(error.contains("yanked"), "{error}");
        assert!(!stripped_http.was_requested("/0.5.0/download"));
    }

    #[test]
    fn registry_yank_observation_survives_between_selection_and_pin_fetches() {
        let user_dirs = carina_core::TestUserDirs::new();
        const ARTIFACT: &[u8] = b"selection-to-pin yank ratchet";
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(ARTIFACT);
        let versions_url = "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions";
        let source = registry_source("carina-rs/aws");
        let config = provider_config("carina-rs/aws", None);
        let mut lock_file = LockFile::default();
        let selection_http = registry_http(ARTIFACT, &shasum).json(
            versions_url,
            r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.4.0","protocols":["1"],"yanked":true}]}"#,
        );

        let selected = resolve_registry_version_with_http(
            dir.path(),
            &source,
            &source_key("carina-rs/aws"),
            &config.name,
            config.version.as_ref(),
            &mut lock_file,
            &selection_http,
        )
        .unwrap();
        assert_eq!(selected, "0.5.0");

        let stripped_pin_http = registry_http(ARTIFACT, &shasum).json(
            versions_url,
            r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.4.0","protocols":["1"]}]}"#,
        );
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            &selected,
            "aws",
            &mut lock_file,
            &stripped_pin_http,
        )
        .unwrap_err();

        assert!(error.contains("0.4.0"), "{error}");
        assert!(error.contains("yanked"), "{error}");
        assert!(!stripped_pin_http.was_requested("/0.5.0/download"));
    }

    #[test]
    fn registry_source_verifies_signature_and_pins_identity() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut lock_file = LockFile::default();

        let path = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap();

        assert_eq!(fs::read(path.as_path()).unwrap(), SIGNED_FIXTURE_ARTIFACT);
        let registry = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap();
        let RegistrySignatureProtection::Required(SignerPinState::Current(pin)) =
            &registry.signature
        else {
            panic!("verified signature must carry current signer pins");
        };
        assert_eq!(pin.source.oidc_issuer, SIGNED_FIXTURE_ISSUER);

        let lock_path = dir.path().join("carina-providers.lock");
        lock_file.save(&lock_path).unwrap();
        let lock_contents = fs::read_to_string(lock_path).unwrap();
        assert!(
            lock_contents.contains(&format!("source_oidc_issuer = {SIGNED_FIXTURE_ISSUER:?}")),
            "{lock_contents}"
        );
    }

    fn assert_fresh_home_registry_lock_pin(mode: LockMode, origin_bytes: &[u8]) {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = "carina-rs/aws";
        let locked_sha256 = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        assert!(fs::read_dir(user_root.path()).unwrap().next().is_none());
        assert!(!user_trust_record_exists(
            &user_dirs,
            &locked_sha256,
            &source_key(source),
        ));

        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source(source),
                    version: SIGNED_FIXTURE_VERSION.into(),
                    constraint: Some(SIGNED_FIXTURE_VERSION.into()),
                },
                sha256: locked_sha256.clone(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: signed_fixture_pin(),
                    transparency_log_present: false,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        let lock_path = provider_lock_path(project.path());
        lock.save(&lock_path).unwrap();
        let lock_before = fs::read(&lock_path).unwrap();
        let wasm_path = cache_path_wasm(
            &ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            SIGNED_FIXTURE_VERSION,
        );
        assert!(!wasm_path.exists());
        assert!(!user_dirs.plugin_cache_dir().exists());
        let artifact_url = "https://downloads.example.test/aws.wasm";
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200)
            .downloadable_bytes(artifact_url, origin_bytes);
        let mut config = provider_config(source, None);
        config.name = "aws".into();
        config.version = Some(VersionConstraint::parse(SIGNED_FIXTURE_VERSION).unwrap());
        let result = resolve_all_with_http(
            &user_dirs,
            project.path(),
            &loading_configs(&[config]),
            mode,
            &http,
        );

        if mode == LockMode::Locked {
            assert_eq!(fs::read(&lock_path).unwrap(), lock_before);
        }
        assert_eq!(http.request_count(artifact_url), 1);
        if origin_bytes != SIGNED_FIXTURE_ARTIFACT {
            assert!(!user_dirs.trust_record_dir().exists());
            assert!(!user_trust_record_exists(
                &user_dirs,
                &locked_sha256,
                &source_key(source),
            ));
            assert!(!user_trust_record_exists(
                &user_dirs,
                &sha256_bytes(origin_bytes),
                &source_key(source),
            ));
            assert!(!wasm_path.exists());
            let error = result.expect_err("registry bytes must match the committed lock checksum");
            assert!(
                error.to_ascii_lowercase().contains("sha256")
                    && error.contains(&locked_sha256)
                    && error.contains(&sha256_bytes(origin_bytes)),
                "expected an origin checksum rejection, got: {error}"
            );
        } else {
            let resolved = result.unwrap_or_else(|error| {
                panic!("a matching registry lock must work on a fresh HOME: {error}")
            });
            let installed = resolved.get("aws").unwrap();
            assert_eq!(installed.as_path(), wasm_path.as_path());
            assert_eq!(fs::read(installed.as_path()).unwrap(), origin_bytes);
            assert!(user_trust_record_exists(
                &user_dirs,
                &locked_sha256,
                &source_key(source),
            ));
            assert_eq!(http.request_count(SIGNED_FIXTURE_BUNDLE_URL), 1);
        }
    }

    #[test]
    fn fresh_home_lock_pin_registry_normal_verifies_origin() {
        assert_fresh_home_registry_lock_pin(LockMode::Normal, SIGNED_FIXTURE_ARTIFACT);
    }

    #[test]
    fn fresh_home_lock_pin_registry_locked_verifies_origin() {
        assert_fresh_home_registry_lock_pin(LockMode::Locked, SIGNED_FIXTURE_ARTIFACT);
    }

    #[test]
    fn fresh_home_lock_pin_registry_locked_rejects_mismatching_origin() {
        assert_fresh_home_registry_lock_pin(LockMode::Locked, b"changed registry provider");
    }

    #[test]
    fn registry_signed_origin_with_non_carina_signer_requires_explicit_consent() {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = "carina-rs/aws";
        let version = SIGNED_FIXTURE_VERSION;
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut lock = LockFile::default();

        resolve_provider_with_http_in(
            &user_dirs,
            project.path(),
            &provider_source(source),
            version,
            "aws",
            &mut lock,
            &http,
        )
        .unwrap();
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, None);
        config.name = "aws".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        let load = load_for_consent_test(&installed, &user_dirs);
        assert!(load.carina_rs_signed().is_none());

        assert_eq!(
            http.request_count("https://downloads.example.test/aws.wasm"),
            1
        );
        assert!(
            snapshot_tree(user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some())
        );
    }

    #[test]
    fn registry_user_trust_requires_verified_signature() {
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let unsigned_project = tempfile::tempdir().unwrap();
        let unsigned_bytes = b"unsigned registry provider";
        let unsigned_http = registry_http(unsigned_bytes, &sha256_bytes(unsigned_bytes));
        let mut unsigned_lock = LockFile::default();

        resolve_provider_with_http_in(
            &user_dirs,
            unsigned_project.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut unsigned_lock,
            &unsigned_http,
        )
        .unwrap();

        assert!(
            !user_dirs.trust_record_dir().exists(),
            "checksum-only cross-host downloads must not mint registry trust"
        );

        let signed_project = tempfile::tempdir().unwrap();
        let signed_http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut signed_lock = LockFile::default();
        resolve_provider_with_http_in(
            &user_dirs,
            signed_project.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut signed_lock,
            &signed_http,
        )
        .unwrap();

        assert!(
            snapshot_tree(user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some()),
            "checksum plus verified signature must mint registry trust"
        );
    }

    #[test]
    fn registry_installed_artifact_without_user_trust_is_redownloaded() {
        let project = tempfile::tempdir().unwrap();
        let first_user_root = tempfile::tempdir().unwrap();
        let second_user_root = tempfile::tempdir().unwrap();
        let first_user_dirs = UserDirs::under(first_user_root.path());
        let second_user_dirs = UserDirs::under(second_user_root.path());
        let source = "carina-rs/aws";
        let version = SIGNED_FIXTURE_VERSION;
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut lock = LockFile::default();

        resolve_provider_with_http_in(
            &first_user_dirs,
            project.path(),
            &provider_source(source),
            version,
            "aws",
            &mut lock,
            &http,
        )
        .unwrap();
        resolve_provider_with_http_in(
            &second_user_dirs,
            project.path(),
            &provider_source(source),
            version,
            "aws",
            &mut lock,
            &http,
        )
        .unwrap();

        assert_eq!(
            http.request_count("https://downloads.example.test/aws.wasm"),
            2
        );
        assert!(
            snapshot_tree(second_user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some())
        );
    }

    #[test]
    fn third_party_registry_init_records_origin_trust_and_reuses_cache() {
        let project = tempfile::tempdir().unwrap();
        let user_home = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_home.path());
        let source = "example/widget";
        let version = SIGNED_FIXTURE_VERSION;
        let versions_url = "https://registry.carina-rs.dev/v1/providers/example/widget/versions";
        let metadata_url =
            "https://registry.carina-rs.dev/v1/providers/example/widget/0.0.0-main.1/download";
        let artifact_url = "https://downloads.example.test/widget.wasm";
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                versions_url,
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1","protocols":["1"]}]}"#,
            )
            .json(
                metadata_url,
                &format!(
                    r#"{{
                        "protocols":["1"],
                        "filename":"widget.wasm",
                        "download_url":"{artifact_url}",
                        "shasum":"{shasum}",
                        "shasum_authored_by":"registry",
                        "signature":{{
                            "type":"sigstore-bundle",
                            "certificate_identity":"{SIGNED_FIXTURE_IDENTITY}",
                            "certificate_oidc_issuer":"{SIGNED_FIXTURE_ISSUER}",
                            "bundle_url":"{SIGNED_FIXTURE_BUNDLE_URL}"
                        }}
                    }}"#
                ),
            )
            .response(SIGNED_FIXTURE_BUNDLE_URL, 200, SIGNED_FIXTURE_BUNDLE)
            .downloadable_bytes(artifact_url, SIGNED_FIXTURE_ARTIFACT);
        let mut lock = LockFile::default();

        for _ in 0..2 {
            resolve_provider_with_http_in(
                &user_dirs,
                project.path(),
                &provider_source(source),
                version,
                "widget",
                &mut lock,
                &http,
            )
            .expect("third-party registry init must store its origin proof");
        }

        assert_eq!(http.request_count(artifact_url), 1);
        assert!(
            snapshot_tree(user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some()),
            "every remote source uses the same origin-proof records",
        );
    }

    #[test]
    fn registry_source_prints_first_use_pin_notice_once() {
        const CHILD_ENV: &str = "CARINA_TEST_FIRST_USE_PIN_NOTICE";
        const TEST_NAME: &str =
            "provider_resolver::tests::registry_source_prints_first_use_pin_notice_once";

        if std::env::var_os(CHILD_ENV).is_some() {
            let user_dirs = carina_core::TestUserDirs::new();
            let dir = tempfile::tempdir().unwrap();
            let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
            let mut lock_file = LockFile::default();
            resolve_provider_with_http(
                &user_dirs,
                dir.path(),
                &provider_source("carina-rs/aws"),
                SIGNED_FIXTURE_VERSION,
                "aws",
                &mut lock_file,
                &http,
            )
            .unwrap();
            resolve_provider_with_http(
                &user_dirs,
                dir.path(),
                &provider_source("carina-rs/aws"),
                SIGNED_FIXTURE_VERSION,
                "aws",
                &mut lock_file,
                &http,
            )
            .unwrap();
            return;
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([TEST_NAME, "--exact", "--nocapture"])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "child test failed: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        let notice = "carina: updated verified signer pins for carina-rs/aws: FirstContact";
        assert_eq!(stderr.matches(&notice).count(), 1, "{stderr}");
    }

    #[test]
    fn registry_source_reverifies_cached_artifact_against_pinned_identity() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut lock_file = LockFile::default();

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap();

        assert_eq!(http.request_count(SIGNED_FIXTURE_BUNDLE_URL), 2);
        assert_eq!(
            http.request_count("https://downloads.example.test/aws.wasm"),
            1
        );
    }

    #[test]
    fn registry_source_ignores_declared_identity_and_uses_verified_certificate() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let mut lock_file = LockFile::default();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let mismatched_http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":{{"type":"sigstore-bundle","certificate_identity":"deliberately-wrong","certificate_oidc_issuer":"https://wrong.example.test","bundle_url":"{SIGNED_FIXTURE_BUNDLE_URL}"}}}}"#
            ),
        );

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &mismatched_http,
        )
        .expect("untrusted identity declarations must not override the verified certificate");
        let pins = lock_file
            .known_registry_ratchets("carina-rs/aws")
            .unwrap()
            .signature;
        let RegistrySignatureProtection::Required(SignerPinState::Current(pins)) = pins else {
            panic!("verified certificate must establish current pins");
        };
        assert_eq!(pins.source.oidc_issuer, SIGNED_FIXTURE_ISSUER);
    }

    #[test]
    fn fresh_registry_artifact_stays_staged_when_real_verifier_rejects_signer() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let aws = captured_identity(CAPTURED_AWS_STABLE_BUNDLE);
        let aws_source = SourcePin {
            oidc_issuer: aws.source().oidc_issuer.clone(),
            repository_owner_id: aws.source().repository_owner_id.clone(),
            repository_id: aws.source().repository_id.clone(),
        };
        let mut lock_file = LockFile {
            version: LockFile::CURRENT_VERSION,
            registry_host: registry_host_table(
                "registry.carina-rs.dev",
                "https://registry.carina-rs.dev/v1/providers/",
            ),
            provider: vec![LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::Version {
                    source: registry_source("carina-rs/aws"),
                    version: CAPTURED_AWS_STABLE_VERSION.into(),
                    constraint: None,
                },
                sha256: "captured-aws-artifact-shasum".into(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: RegistrySignatureProtection::Required(SignerPinState::Current(
                        CurrentSignerPins {
                            source: aws_source,
                            workflows: WorkflowPins::Stable(WorkflowPin(
                                aws.workflow().to_string(),
                            )),
                        },
                    )),
                    transparency_log_present: false,
                }),
            }],
            egress: BTreeMap::new(),
            credentials: BTreeMap::new(),
            unpinned_registry_ratchets: UnpinnedRegistryRatchets::default(),
        };
        let before = lock_file.to_toml_string().unwrap();
        lock_file.save(&provider_lock_path(dir.path())).unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        struct AssertArtifactUnpublishedOnBundleFetch {
            inner: FakeRegistryHttp,
            final_path: PathBuf,
        }

        impl RegistryHttp for AssertArtifactUnpublishedOnBundleFetch {
            fn get(&self, request: RegistryHttpRequest<'_>) -> Result<HttpResponse, String> {
                if request.url() == SIGNED_FIXTURE_BUNDLE_URL {
                    assert!(
                        !self.final_path.exists(),
                        "fresh artifact bytes must remain staged until signer acceptance"
                    );
                }
                self.inner.get(request)
            }

            fn download_into(
                &self,
                url: &RegistryResourceUrl,
                out: &mut StagedArtifact<'_>,
            ) -> Result<(), RegistryDownloadError> {
                self.inner.download_into(url, out)
            }
        }

        let artifact_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &source_key("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
        );
        let download_response = format!(
            r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":{{"type":"sigstore-bundle","certificate_identity":{:?},"certificate_oidc_issuer":{:?},"bundle_url":"{SIGNED_FIXTURE_BUNDLE_URL}"}}}}"#,
            aws.certificate_san(),
            aws.source().oidc_issuer,
        );
        let http = AssertArtifactUnpublishedOnBundleFetch {
            inner: signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200)
                .json(SIGNED_FIXTURE_DOWNLOAD_URL, &download_response),
            final_path: artifact_path.as_path().to_path_buf(),
        };

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .expect_err("the verified conformance certificate must not satisfy the AWS source pin");

        assert!(
            error.contains("certificate source differs from the lock pin"),
            "{error}"
        );
        assert!(
            error.contains(&format!(
                "`carina providers repin-identity carina-rs/aws {}`",
                dir.path().display()
            )),
            "{error}"
        );
        assert!(http.inner.was_requested(SIGNED_FIXTURE_BUNDLE_URL));
        assert!(
            http.inner
                .was_requested("https://downloads.example.test/aws.wasm")
        );
        assert_eq!(lock_file.to_toml_string().unwrap(), before);
        assert_eq!(
            fs::read_to_string(provider_lock_path(dir.path())).unwrap(),
            before
        );
        assert!(
            !artifact_path.exists(),
            "an artifact rejected with SourceMismatch must not remain cached"
        );
        assert_empty_artifact_directory(artifact_path.parent().unwrap());

        lock_file
            .prepare_registry_identity_repin("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .expect("identity re-pin must clear a verified signer-source mismatch");
        assert!(artifact_path.exists());
    }

    #[test]
    fn registry_source_rejects_signature_downgrade_when_identity_is_pinned() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let initial_http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut lock_file = LockFile::default();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &initial_http,
        )
        .unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let unsigned_http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}"}}"#
            ),
        );

        for operation in [
            ProviderRecovery::Rebootstrap,
            ProviderRecovery::IdentityRepin,
        ] {
            let mut recovered = lock_file.clone();
            match operation {
                ProviderRecovery::Rebootstrap => recovered
                    .prepare_registry_rebootstrap("carina-rs/aws")
                    .unwrap()
                    .commit()
                    .unwrap(),
                ProviderRecovery::IdentityRepin => recovered
                    .prepare_registry_identity_repin("carina-rs/aws")
                    .unwrap()
                    .commit()
                    .unwrap(),
            }
            let error = resolve_provider_with_http(
                &user_dirs,
                dir.path(),
                &provider_source("carina-rs/aws"),
                SIGNED_FIXTURE_VERSION,
                "aws",
                &mut recovered,
                &unsigned_http,
            )
            .expect_err("provider-scoped recoveries must preserve signature presence");
            assert!(error.contains("signatures as required"), "{error}");
            assert!(
                error.contains("No sanctioned recovery operation clears this refusal."),
                "{error}"
            );
        }

        lock_file
            .prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap()
            .commit();
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &unsigned_http,
        )
        .expect_err("discovery re-pin must preserve signature presence");
        assert!(error.contains("signature"), "{error}");
        assert!(error.contains("no override"), "{error}");
        assert!(error.contains("signatures as required"), "{error}");
        assert!(
            error.contains("No sanctioned recovery operation clears this refusal."),
            "{error}"
        );
        assert!(
            !error.contains("carina providers repin-identity"),
            "{error}"
        );
        assert!(!unsigned_http.was_requested("https://downloads.example.test/aws.wasm"));
    }

    #[test]
    fn registry_source_reuses_existing_signature_identity_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: SIGNED_FIXTURE_VERSION.into(),
                        constraint: None,
                    },
                    sha256: shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: signed_fixture_pin(),
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap();

        let registry = lock_file
            .find_by_source("carina-rs/aws")
            .unwrap()
            .registry
            .as_ref()
            .unwrap();
        let RegistrySignatureProtection::Required(SignerPinState::Current(pin)) =
            &registry.signature
        else {
            panic!("signed registry lock must retain current signer pins");
        };
        assert_eq!(pin.source.oidc_issuer, SIGNED_FIXTURE_ISSUER);
    }

    #[test]
    fn registry_source_rejects_oversized_signature_bundle_and_drops_staged_download() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let oversized = vec![b' '; MAX_SIGNATURE_BUNDLE_BYTES + 1];
        let http = signed_registry_http(&oversized, 200);
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("exceeding"), "{error}");
        assert!(error.contains("no override"), "{error}");
        assert!(
            !error.contains("carina providers repin-identity"),
            "{error}"
        );
        let artifact_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &source_key("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
        );
        assert!(!artifact_path.exists());
        assert_empty_artifact_directory(artifact_path.parent().unwrap());
    }

    #[test]
    fn registry_source_rejects_non_https_signature_bundle_url() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let bundle_url = "http://downloads.example.test/aws.sigstore.json";
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":{{"type":"sigstore-bundle","certificate_identity":"{SIGNED_FIXTURE_IDENTITY}","certificate_oidc_issuer":"{SIGNED_FIXTURE_ISSUER}","bundle_url":"{bundle_url}"}}}}"#
            ),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("HTTPS"), "{error}");
        assert!(error.contains("no override"), "{error}");
        assert_eq!(http.request_count(bundle_url), 0);
        let artifact_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &source_key("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
        );
        assert!(!artifact_path.exists());
        assert_empty_artifact_directory(artifact_path.parent().unwrap());
    }

    #[test]
    fn registry_source_rejects_non_https_download_url_before_requesting_it() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let download_url = "http://169.254.169.254/latest/meta-data/";
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
            &format!(r#"{{"download_url":"{download_url}","shasum":"{shasum}"}}"#),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert_eq!(http.request_count(download_url), 0);
        assert_eq!(
            error,
            "registry download URL must use HTTPS: http://169.254.169.254"
        );
    }

    #[test]
    fn registry_source_rejects_download_url_with_userinfo_before_requesting_it() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let download_url = "https://user:pass@downloads.example.test/aws.wasm";
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
            &format!(r#"{{"download_url":"{download_url}","shasum":"{shasum}"}}"#),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert_eq!(http.request_count(download_url), 0);
        assert_eq!(error, "registry download URL must not contain userinfo");
        assert!(!error.contains("user:pass"), "{error}");
    }

    #[test]
    fn registry_source_allows_cross_origin_https_download_url() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"cross-origin registry wasm bytes";
        let shasum = sha256_bytes(body);
        let download_url = "https://downloads.example.test/aws.wasm";
        let http = registry_http(body, &shasum);
        let mut lock_file = LockFile::default();

        let path = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .expect("an HTTPS download URL may use a different origin from the registry API");

        assert_eq!(fs::read(path.as_path()).unwrap(), body);
        assert_eq!(http.request_count(download_url), 1);
    }

    #[test]
    fn lock_load_rejects_partial_registry_identity_pin() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("carina-providers.lock");
        let one_sided_pin = format!(
            r#"version = 6

[registry_host."registry.carina-rs.dev"]
discovery_pin_present = true

[registry_host."registry.carina-rs.dev".discovery_values]
"providers.v1" = "https://registry.carina-rs.dev/v1/providers/"

[[provider]]
name = "aws"
source = "carina-rs/aws"
mode = "version"
version = "0.5.0"
sha256 = "abc"

[provider.registry]
resolved_hostname = "registry.carina-rs.dev"
sequence_present = true
sequence = 7
sequence_anchor_established = true
sequence_anchor = 7
valid_until_present = true
signature_state = "required_current"
source_repository_id = {SIGNED_FIXTURE_IDENTITY:?}
transparency_log_present = false
"#
        );

        let direct_error =
            LockFile::from_toml_str(&one_sided_pin, Path::new("carina-providers.lock"))
                .unwrap_err();
        assert!(
            direct_error.to_string().contains("inconsistent"),
            "{direct_error}"
        );
        fs::write(&lock_path, one_sided_pin).unwrap();

        let error = load_lock_file_for_test(&lock_path).unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.contains("inconsistent"), "{error}");
        assert!(rendered.contains("source"), "{error}");
    }

    #[test]
    fn registry_source_rejects_tampered_signature_bundle_and_removes_download() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let mut bundle: serde_json::Value = serde_json::from_slice(SIGNED_FIXTURE_BUNDLE).unwrap();
        let encoded = bundle["verificationMaterial"]["tlogEntries"][0]["canonicalizedBody"]
            .as_str()
            .unwrap();
        let mut canonicalized_body = BASE64_STANDARD.decode(encoded).unwrap();
        canonicalized_body[0] ^= 1;
        bundle["verificationMaterial"]["tlogEntries"][0]["canonicalizedBody"] =
            serde_json::json!(BASE64_STANDARD.encode(canonicalized_body));
        let bundle = serde_json::to_vec(&bundle).unwrap();
        let http = signed_registry_http(&bundle, 200);
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("signature verification"), "{error}");
        assert!(error.contains("no override"), "{error}");
        assert!(
            error.contains(&format!(
                "registry provider 'aws' (carina-rs/aws@{SIGNED_FIXTURE_VERSION})"
            )),
            "{error}"
        );
        assert!(
            !cache_path_wasm(
                &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
                &source_key("carina-rs/aws"),
                SIGNED_FIXTURE_VERSION
            )
            .exists()
        );
    }

    #[test]
    fn registry_source_rejects_unknown_signature_type() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":{{"type":"something-else","certificate_identity":"{SIGNED_FIXTURE_IDENTITY}","certificate_oidc_issuer":"{SIGNED_FIXTURE_ISSUER}","bundle_url":"{SIGNED_FIXTURE_BUNDLE_URL}"}}}}"#
            ),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("something-else"), "{error}");
        assert!(!http.was_requested("aws.wasm"));
    }

    #[test]
    fn registry_ratchet_unsupported_signature_type_records_transparency_log_presence() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":{{"type":"something-else","certificate_identity":"{SIGNED_FIXTURE_IDENTITY}","certificate_oidc_issuer":"{SIGNED_FIXTURE_ISSUER}","bundle_url":"{SIGNED_FIXTURE_BUNDLE_URL}"}},"transparency_log":{{"observed":true}}}}"#
            ),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("something-else"), "{error}");
        let lock_contents = saved_lock_contents(dir.path());
        assert!(
            lock_contents.contains("transparency_log_present = true"),
            "the accepted presence promotion must be durable before signature-type rejection: {lock_contents}"
        );
        assert!(!lock_contents.contains(SIGNED_FIXTURE_IDENTITY));
        assert!(!http.was_requested("aws.wasm"));
    }

    #[test]
    fn registry_source_rejects_signature_bundle_http_error() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let initial_http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut lock_file = LockFile::default();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &initial_http,
        )
        .unwrap();
        let http = signed_registry_http(b"not found", 404);

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("404"), "{error}");
        assert!(
            error.contains("cannot fetch the signature bundle"),
            "{error}"
        );
        assert!(
            error.contains("signature verification cannot proceed"),
            "{error}"
        );
        assert!(error.contains("no override"), "{error}");
        assert!(
            error.contains(&format!(
                "registry provider 'aws' (carina-rs/aws@{SIGNED_FIXTURE_VERSION})"
            )),
            "{error}"
        );
        assert!(
            !error.contains("Sigstore signature verification failed"),
            "{error}"
        );
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &source_key("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
        );
        assert_eq!(fs::read(wasm_path).unwrap(), SIGNED_FIXTURE_ARTIFACT);
        assert_eq!(
            http.request_count("https://downloads.example.test/aws.wasm"),
            0
        );
    }

    #[test]
    fn registry_source_rejects_signature_bundle_transport_error() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let unavailable_bundle_url = "https://downloads.example.test/unavailable.sigstore.json";
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":{{"type":"sigstore-bundle","certificate_identity":"{SIGNED_FIXTURE_IDENTITY}","certificate_oidc_issuer":"{SIGNED_FIXTURE_ISSUER}","bundle_url":"{unavailable_bundle_url}"}}}}"#
            ),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(
            error.contains("cannot fetch the signature bundle"),
            "{error}"
        );
        assert!(error.contains("unexpected test URL"), "{error}");
        assert!(
            error.contains("signature verification cannot proceed"),
            "{error}"
        );
        assert!(error.contains("no override"), "{error}");
        assert!(
            error.contains(&format!(
                "registry provider 'aws' (carina-rs/aws@{SIGNED_FIXTURE_VERSION})"
            )),
            "{error}"
        );
        assert!(
            !error.contains("Sigstore signature verification failed"),
            "{error}"
        );
        let artifact_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &source_key("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
        );
        assert!(!artifact_path.exists());
        assert_empty_artifact_directory(artifact_path.parent().unwrap());
    }

    #[test]
    fn registry_source_rejects_malformed_signature_block() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":{{"type":"sigstore-bundle"}}}}"#
            ),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(error.contains("signature"), "{error}");
        assert!(error.contains("no override"), "{error}");
        assert!(!http.was_requested("aws.wasm"));
    }

    #[test]
    fn registry_source_does_not_treat_null_signature_as_absent() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let shasum = sha256_bytes(SIGNED_FIXTURE_ARTIFACT);
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200).json(
            SIGNED_FIXTURE_DOWNLOAD_URL,
            &format!(
                r#"{{"download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","signature":null}}"#
            ),
        );
        let mut lock_file = LockFile::default();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(
            error.starts_with("Failed to parse registry JSON from"),
            "{error}"
        );
        assert!(error.contains("malformed registry signature"), "{error}");
        assert!(error.contains("no override"), "{error}");
        assert!(!http.was_requested("aws.wasm"));
    }

    #[test]
    fn registry_source_resolves_sections_1_2_3_and_verifies_registry_shasum() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum);
        let mut lock_file = LockFile::default();

        let path = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap();

        assert_eq!(fs::read(path.as_path()).unwrap(), body);
        assert!(http.was_requested("/.well-known/carina.json"));
        assert!(http.was_requested("/v1/providers/carina-rs/aws/versions"));
        assert!(http.was_requested("/v1/providers/carina-rs/aws/0.5.0/download"));

        let entry = lock_file.find_by_source("carina-rs/aws").unwrap();
        assert_eq!(entry.sha256, shasum);
        let registry = entry
            .registry
            .as_ref()
            .expect("registry pin must be recorded");
        assert_eq!(registry.resolved_hostname(), "registry.carina-rs.dev");
        let host_pin = lock_file
            .registry_host
            .get(registry.resolved_hostname())
            .and_then(RegistryHostLock::pin_for_test)
            .expect("registry host pin must be recorded");
        assert_eq!(
            host_pin.api_base_url(),
            "https://registry.carina-rs.dev/v1/providers/"
        );
        assert_eq!(registry.sequence, RegistrySequence::Present(7));
        assert_eq!(registry.signature, RegistrySignatureProtection::NotRequired);
    }

    #[test]
    fn registry_discovery_pin_ignores_document_reserialization() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let mut lock_file = LockFile::default();
        let api_base_url = "https://registry.carina-rs.dev/v1/providers/";

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(r#"{"providers.v1":"/v1/providers/"}"#, api_base_url),
        )
        .unwrap();

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(
                "{\n  \"providers.v1\": \"/v1/providers/\"\n}\n",
                api_base_url,
            ),
        )
        .expect("different JSON bytes with the same consumed value must retain the pin");
    }

    #[test]
    fn registry_discovery_pin_ignores_unconsumed_fields() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let mut lock_file = LockFile::default();
        let api_base_url = "https://registry.carina-rs.dev/v1/providers/";

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(r#"{"providers.v1":"/v1/providers/"}"#, api_base_url),
        )
        .unwrap();

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(
                r#"{"modules.v1":"/v1/modules/","providers.v1":"/v1/providers/"}"#,
                api_base_url,
            ),
        )
        .expect("a discovery field this client does not consume must not trip the pin");
    }

    #[test]
    fn registry_discovery_pin_rejects_relocated_providers_api_with_repin_remediation() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let mut lock_file = LockFile::default();

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(
                r#"{"providers.v1":"/v1/providers/"}"#,
                "https://registry.carina-rs.dev/v1/providers/",
            ),
        )
        .unwrap();

        let relocated_http = registry_http_with_discovery(
            r#"{"providers.v1":"/v2/providers/"}"#,
            "https://registry.carina-rs.dev/v2/providers/",
        );
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &relocated_http,
        )
        .unwrap_err();

        assert!(
            error.contains("pinned discovery values mismatch"),
            "{error}"
        );
        assert!(
            error.contains(&format!(
                "`carina providers repin-discovery registry.carina-rs.dev {}`",
                dir.path().display()
            )),
            "{error}"
        );
        assert!(
            !relocated_http.was_requested("/v2/providers/carina-rs/aws"),
            "a changed API base was used before its pin was verified"
        );

        lock_file
            .prepare_registry_discovery_repin("registry.carina-rs.dev")
            .unwrap()
            .commit();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &relocated_http,
        )
        .expect("discovery re-pin must authorize and replace the relocated API-base pin");
        assert!(relocated_http.was_requested("/v2/providers/carina-rs/aws"));
    }

    #[test]
    fn registry_https_diagnostic_contains_only_scheme_and_host() {
        for (url, origin) in [
            (
                "http://downloads.example.test:8080/private/file?token=secret#fragment",
                "http://downloads.example.test",
            ),
            (
                "ftp://downloads.example.test/private/file?token=secret",
                "ftp://downloads.example.test",
            ),
        ] {
            let error = parse_registry_resource_url(url, "registry download URL").unwrap_err();
            assert_eq!(
                error,
                format!("registry download URL must use HTTPS: {origin}")
            );
        }
    }

    #[test]
    fn registry_resource_url_requires_https_host_and_no_userinfo() {
        for url in [
            "http://downloads.example.test/aws.wasm",
            "file:///tmp/aws.wasm",
            "ftp://downloads.example.test/aws.wasm",
            "data:application/wasm;base64,AGFzbQ==",
        ] {
            assert!(
                matches!(
                    RegistryResourceUrl::parse(url),
                    Err(RegistryResourceUrlError::MustUseHttps)
                ),
                "non-HTTPS registry resource URL was accepted: {url}"
            );
        }

        for url in ["https://", "/relative/aws.wasm"] {
            assert!(
                RegistryResourceUrl::parse(url).is_err(),
                "hostless registry resource URL was accepted: {url}"
            );
        }

        assert!(matches!(
            RegistryResourceUrl::parse("https://user:pass@downloads.example.test/aws.wasm"),
            Err(RegistryResourceUrlError::ContainsUserinfo)
        ));
        assert!(RegistryResourceUrl::parse("https://downloads.example.test/aws.wasm").is_ok());
    }

    #[test]
    fn ureq_transport_selects_redirect_policy_by_request_type() {
        let discovery = UreqRegistryHttp::agent(RegistryHttpRequest::Discovery(
            "https://registry.example.test/.well-known/carina.json",
        ));
        let resource_url =
            RegistryResourceUrl::parse("https://registry.example.test/v1/providers/").unwrap();
        let resource = UreqRegistryHttp::agent(RegistryHttpRequest::Resource(&resource_url));

        assert_eq!(discovery.max_redirects(), 0);
        assert!(!discovery.https_only());
        assert_eq!(resource.max_redirects(), 10);
        assert!(resource.https_only());
    }

    #[test]
    fn ureq_registry_download_idle_timeout() {
        use crate::http_agent::tests::{Response, Server, agent, assert_idle_error};
        for response in [Response::NoHeaders, Response::PartialBody] {
            let server = Server::start(response);
            let http = UreqRegistryHttp::with_agent(agent());
            let project = tempfile::tempdir().unwrap();
            let project = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
            let install_lock = ProviderInstallLock::acquire(&project).unwrap();
            let path = cache_path_wasm(&project, &source_key("carina-rs/aws"), "0.5.0");
            let mut staged = StagedArtifact::for_project(&install_lock, &path).unwrap();
            let started = std::time::Instant::now();
            let error = http
                .download_into(
                    &RegistryResourceUrl::loopback_for_test(&server.url),
                    &mut staged,
                )
                .unwrap_err()
                .to_string();
            assert_idle_error(&error, started.elapsed());
        }
    }

    #[test]
    fn ureq_registry_get_idle_timeout() {
        use crate::http_agent::tests::{Response, Server, agent, assert_idle_error};
        for response in [Response::NoHeaders, Response::PartialBody] {
            let server = Server::start(response);
            let http = UreqRegistryHttp::with_agent(agent());
            let started = std::time::Instant::now();
            let error = http
                .get(RegistryHttpRequest::Discovery(&server.url))
                .unwrap_err();
            assert_idle_error(&error, started.elapsed());
        }
    }

    #[test]
    fn registry_download_status_only_exposes_host() {
        let error = RegistryDownloadError::HttpStatus {
            status: 403,
            url: "https://user:password@downloads.example.test/private-provider?token=secret"
                .into(),
        }
        .to_string();
        assert!(error.contains("downloads.example.test"), "{error}");
        assert!(error.contains("403"), "{error}");
        for secret in [
            "user",
            "password",
            "private-provider",
            "token",
            "secret",
            "https://",
        ] {
            assert!(!error.contains(secret), "{error}");
        }
    }

    #[test]
    fn signature_bundle_transport_error_only_exposes_host() {
        let url = "https://downloads.example.test/private-bundle?token=secret";
        let http = FixtureRegistryHttp::default()
            .transport_error(url, "no data received from downloads.example.test for 60s");
        let signature = RegistrySignature {
            r#type: "sigstore-bundle".into(),
            bundle_url: url.into(),
        };
        let error = fetch_signature_bundle(&signature, &http).unwrap_err();
        assert!(error.contains("downloads.example.test"), "{error}");
        assert!(error.contains("no override"), "{error}");
        for secret in ["private-bundle", "token", "secret", "https://"] {
            assert!(!error.contains(secret), "{error}");
        }
    }

    struct FailedGithubDownload {
        metadata: FixtureGithubHttp,
        download_url: String,
    }

    impl GithubHttp for FailedGithubDownload {
        fn get(
            &self,
            request: crate::github::GithubRequest,
        ) -> Result<crate::github::GithubResponse, crate::github::GithubApiError> {
            if request.url() == self.download_url {
                Err(crate::github::GithubApiError::Http(
                    "no data received from api.github.com for 60s".into(),
                ))
            } else {
                self.metadata.get(request)
            }
        }
    }

    #[test]
    fn github_release_download_failure_has_provider_context() {
        const PROVIDER_NAME: &str = "wx_provider";
        const SOURCE: &str = "github.com/acme/weather";
        assert!(!SOURCE.contains(PROVIDER_NAME));
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let http = FailedGithubDownload {
            metadata: FixtureGithubHttp::default().json(
                "https://api.github.com/repos/acme/weather/releases/latest",
                r#"{"tag_name":"v0.5.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            ),
            download_url: github_asset_url(SOURCE, 42),
        };
        let github = GithubApi::new(&http, None);
        let mut config = provider_config(SOURCE, None);
        config.name = PROVIDER_NAME.into();
        let error = super::resolve_all_with_http(
            &user_dirs,
            &install_lock,
            &loading_configs(&[config]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap_err();
        let ResolveAllError::Other(error) = error else {
            panic!("unexpected typed resolution error: {error:?}");
        };
        assert!(
            error.contains(&format!("provider '{PROVIDER_NAME}'")),
            "{error}"
        );
        assert_eq!(error.matches(PROVIDER_NAME).count(), 1, "{error}");
        assert!(error.contains("api.github.com"), "{error}");
        assert!(error.contains("no data received"), "{error}");
        assert!(error.contains("release asset id 42"), "{error}");
    }

    #[test]
    fn revision_configs_at_same_sha_retain_their_own_lock_rows() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        // Each checksum needs its own origin trust record, so the second
        // revision downloads its bytes despite sharing the first cache path.
        let source = "github.com/carina-rs/carina-provider-awscc";
        let repo = RepoSlug::try_from(&github_source(source)).unwrap();
        let sha = commit_sha(TEST_COMMIT_SHA);
        let main_bytes = b"provider from main".as_slice();
        let sha_bytes = b"provider from SHA".as_slice();
        let mut main_config = provider_config(source, Some("main"));
        main_config.name = "weather_main".into();
        let mut sha_config = provider_config(source, Some(sha.as_str()));
        sha_config.name = "weather_sha".into();
        let configs = loading_configs(&[main_config, sha_config]);
        // Keep both resolution slots, including their distinct artifact pins.
        let lock = LockFile {
            provider: configs
                .iter()
                .zip([(42, main_bytes), (99, sha_bytes)])
                .map(|(config, (artifact_id, bytes))| LockEntry {
                    name: config.name().into(),
                    kind: LockEntryKind::Revision {
                        source: github_source(source),
                        revision: config.revision().unwrap().into(),
                        resolved_sha: sha.clone(),
                        artifact_id: ArtifactId::from_lock(artifact_id),
                    },
                    sha256: sha256_bytes(bytes),
                    registry: None,
                })
                .collect(),
            ..LockFile::default()
        };
        let expected_rows = lock.provider.clone();
        let http = FixtureGithubHttp::default().json(
            repo.commit_url(&crate::github_location::GitRef::new(sha.to_string()).unwrap())
                .unwrap()
                .as_str(),
            format!(r#"{{"sha":"{sha}"}}"#),
        );
        let http = github_revision_artifact_fixture(http, source, 42, main_bytes);
        let http = github_revision_artifact_fixture(http, source, 99, sha_bytes);
        let github = GithubApi::new(&http, Some("fixture-token"));
        let install_lock =
            ProviderInstallLock::acquire(&ResolvedPath::new(project.path()).unwrap()).unwrap();
        let mut lock = install_lock.guard_lock_file_for_test(lock);
        let registry = FixtureRegistryHttp::default();
        let mut artifacts = Vec::new();

        for config in &configs {
            let resolved = super::resolve_config_with_clients(
                &user_dirs,
                config,
                config.source().unwrap(),
                &mut lock,
                LockMode::Normal,
                &registry,
                &github,
            )
            .expect("each revision must resolve against its own lock row");
            let ResolvedProviderArtifact::Remote(artifact) = resolved else {
                panic!("expected a remote revision artifact");
            };
            artifacts.push(artifact);
        }

        for ((artifact, entry), bytes) in artifacts
            .iter()
            .zip(&expected_rows)
            .zip([main_bytes, sha_bytes])
        {
            let expected =
                lock_artifact_selection(install_lock.project_dir(), entry, "weather").unwrap();
            assert_eq!(artifact.pin(), &expected.pin);
            assert_eq!(artifact.sha256(), entry.sha256);
            assert_eq!(artifact.bytes().as_bytes(), bytes);
        }
        assert_eq!(lock.provider.len(), expected_rows.len());
        for (actual, expected) in lock.provider.iter().zip(&expected_rows) {
            assert_eq!(actual.name, expected.name);
            assert_eq!(actual.kind, expected.kind);
            assert_eq!(actual.sha256, expected.sha256);
        }
        let urls = http.requested_urls();
        for id in [42, 99] {
            assert!(urls.contains(&repo.artifact_zip_url(artifact_id(id)).unwrap().to_string()));
        }
    }

    fn github_revision_artifact_fixture(
        http: FixtureGithubHttp,
        source: &str,
        artifact_id: u64,
        bytes: &[u8],
    ) -> FixtureGithubHttp {
        let repo = RepoSlug::try_from(&github_source(source)).unwrap();
        let artifact_id = ArtifactId::from_lock(artifact_id);
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file("provider.wasm", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
        http.json(
            repo.artifact_url(artifact_id).unwrap().as_str(),
            format!(r#"{{"workflow_run":{{"head_sha":"{TEST_COMMIT_SHA}"}}}}"#),
        )
        .bytes(
            repo.artifact_zip_url(artifact_id).unwrap().as_str(),
            zip.finish().unwrap().into_inner(),
        )
    }

    #[test]
    fn revision_normal_recovery_returns_final_lock_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source = "github.com/acme/weather";
        let bytes = b"recovered provider";
        let config = provider_config(source, Some("main")).loading_projection();
        let mut entry = revision_entry(source, "main", TEST_COMMIT_SHA);
        entry.sha256 = sha256_bytes(bytes);
        let mut lock = LockFile::default();
        lock.upsert(entry);
        let http = FixtureGithubHttp::default()
            .response(
                "https://api.github.com/repos/acme/weather/actions/artifacts/42",
                404,
                b"not found",
                &[],
            )
            .json(
                &format!("https://api.github.com/repos/acme/weather/actions/runs?head_sha={TEST_COMMIT_SHA}&status=success&event=push&per_page=100"),
                format!(r#"{{"workflow_runs":[{{"id":7,"event":"push","head_sha":"{TEST_COMMIT_SHA}","head_repository":{{"full_name":"acme/weather"}}}}]}}"#),
            )
            .json(
                "https://api.github.com/repos/acme/weather/actions/runs/7/artifacts?per_page=100",
                r#"{"artifacts":[{"id":99,"name":"replacement-build","expired":false}]}"#,
            );
        let http = github_revision_artifact_fixture(http, source, 99, bytes);
        let github = GithubApi::new(&http, Some("fixture-token"));
        let install_lock =
            ProviderInstallLock::acquire(&ResolvedPath::new(project.path()).unwrap()).unwrap();
        let mut lock = install_lock.guard_lock_file_for_test(lock);

        let resolved = super::resolve_config_with_clients(
            &user_dirs,
            &config,
            config.source().unwrap(),
            &mut lock,
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .expect("the missing pin should recover from matching origin bytes");
        let ResolvedProviderArtifact::Remote(artifact) = resolved else {
            panic!("expected a remote revision artifact");
        };
        assert!(matches!(
            artifact.pin(),
            LockedProviderPin::Revision { artifact_id, .. } if artifact_id.get() == 99
        ));
        lock.save().unwrap();
        let persisted = install_lock.load_lock_file().unwrap().unwrap();
        let entry = persisted
            .find_by_remote_config(&config, &provider_source(source))
            .unwrap();
        let final_selection =
            lock_artifact_selection(install_lock.project_dir(), entry, config.name()).unwrap();
        assert_eq!(artifact.pin(), &final_selection.pin);
        assert_eq!(artifact.sha256(), entry.sha256);
        assert_eq!(artifact.bytes().as_bytes(), bytes);
    }

    #[test]
    fn github_release_normal_resolution_returns_final_lock_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source = "github.com/acme/widget";
        let bytes = b"locked release provider";
        let config = versioned_config(source, "~0.1").loading_projection();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "previous_alias".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse("0.1.0").unwrap(),
                tag: ReleaseTag::from_lock("v0.1.0".into()),
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        let release_url = github_release_by_tag_url(source, "v0.1.0");
        let asset_url = github_asset_url(source, 42);
        let http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"v0.1.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(&asset_url, bytes);
        let github = GithubApi::new(&http, None);
        let install_lock =
            ProviderInstallLock::acquire(&ResolvedPath::new(project.path()).unwrap()).unwrap();
        let mut lock = install_lock.guard_lock_file_for_test(lock);

        let resolved = super::resolve_config_with_clients(
            &user_dirs,
            &config,
            config.source().unwrap(),
            &mut lock,
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .expect("the release should retain its pin after recording and annotation");
        let ResolvedProviderArtifact::Remote(artifact) = resolved else {
            panic!("expected a remote release artifact");
        };
        lock.save().unwrap();
        let persisted = install_lock.load_lock_file().unwrap().unwrap();
        let entry = persisted
            .find_by_remote_config(&config, &provider_source(source))
            .unwrap();
        assert_eq!(entry.name, config.name());
        assert!(matches!(
            &entry.kind,
            LockEntryKind::GithubRelease { constraint, .. }
                if constraint.as_deref() == Some("~0.1")
        ));
        let final_selection =
            lock_artifact_selection(install_lock.project_dir(), entry, config.name()).unwrap();
        assert_eq!(artifact.pin(), &final_selection.pin);
        assert_eq!(artifact.sha256(), entry.sha256);
        assert_eq!(artifact.bytes().as_bytes(), bytes);
        assert_eq!(http.requested_urls(), [release_url, asset_url]);
    }

    #[test]
    fn revision_download_failure_has_provider_context() {
        const PROVIDER_NAME: &str = "wx_provider";
        const SOURCE: &str = "github.com/acme/weather";
        const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
        assert!(!SOURCE.contains(PROVIDER_NAME));
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let http = FailedGithubDownload {
            metadata: FixtureGithubHttp::default()
                .json("https://api.github.com/repos/acme/weather/commits/main",
                    format!(r#"{{"sha":"{SHA}"}}"#))
                .json(&format!("https://api.github.com/repos/acme/weather/actions/runs?head_sha={SHA}&status=success&event=push&per_page=100"),
                    format!(r#"{{"workflow_runs":[{{"id":7,"event":"push","head_sha":"{SHA}","head_repository":{{"full_name":"acme/weather"}}}}]}}"#))
                .json("https://api.github.com/repos/acme/weather/actions/runs/7/artifacts?per_page=100",
                    r#"{"artifacts":[{"id":42,"name":"provider-build","expired":false}]}"#)
                .json("https://api.github.com/repos/acme/weather/actions/artifacts/42",
                    format!(r#"{{"workflow_run":{{"head_sha":"{SHA}"}}}}"#)),
            download_url: "https://api.github.com/repos/acme/weather/actions/artifacts/42/zip".into(),
        };
        let github = GithubApi::new(&http, Some("fixture-token"));
        let mut config = provider_config(SOURCE, Some("main"));
        config.name = PROVIDER_NAME.into();
        let error = super::resolve_all_with_http(
            &user_dirs,
            &install_lock,
            &loading_configs(&[config]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap_err();
        let ResolveAllError::Other(error) = error else {
            panic!("unexpected typed resolution error: {error:?}");
        };
        assert!(
            error.contains(&format!("provider '{PROVIDER_NAME}'")),
            "{error}"
        );
        assert_eq!(error.matches(PROVIDER_NAME).count(), 1, "{error}");
        assert!(error.contains("api.github.com"), "{error}");
        assert!(error.contains("no data received"), "{error}");
        assert!(
            error.contains("candidate artifact 'provider-build'"),
            "{error}"
        );
    }

    #[test]
    fn registry_metadata_stall_has_provider_context() {
        const PROVIDER_NAME: &str = "wx_provider";
        const SOURCE: &str = "carina-rs/aws";
        const VERSIONS_URL: &str =
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions";
        assert!(!SOURCE.contains(PROVIDER_NAME));
        assert!(!VERSIONS_URL.contains(PROVIDER_NAME));
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let http = FixtureRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .transport_error(
                VERSIONS_URL,
                "no data received from registry.carina-rs.dev for 60s",
            );
        let mut config = provider_config(SOURCE, None);
        config.name = PROVIDER_NAME.into();
        let configs = loading_configs(&[config]);
        let single_error =
            super::resolve_single_config_with_http(&user_dirs, &install_lock, &configs[0], &http)
                .unwrap_err();
        let github_http = FixtureGithubHttp::default();
        let github = GithubApi::new(&github_http, None);
        let all_error = super::resolve_all_with_http(
            &user_dirs,
            &install_lock,
            &configs,
            LockMode::Normal,
            &http,
            &github,
        )
        .unwrap_err();
        let ResolveAllError::Other(all_error) = all_error else {
            panic!("unexpected typed resolution error: {all_error:?}");
        };
        for error in [single_error, all_error] {
            assert!(
                error.contains(&format!("provider '{PROVIDER_NAME}'")),
                "{error}"
            );
            assert_eq!(error.matches(PROVIDER_NAME).count(), 1, "{error}");
            assert!(error.contains("registry.carina-rs.dev"), "{error}");
            assert!(error.contains("no data received"), "{error}");
        }
        assert!(http.requested_urls().iter().any(|url| url == VERSIONS_URL));
    }

    #[test]
    fn registry_download_error_preserves_provider_context_and_lock_ownership() {
        const PROVIDER_NAME: &str = "wx_provider";
        const SOURCE: &str = "carina-rs/aws";
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let project_path = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
        let url = "https://downloads.example.test/private-provider.wasm?token=secret";
        assert!(!SOURCE.contains(PROVIDER_NAME));
        assert!(!url.contains(PROVIDER_NAME));
        let http = FixtureRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"versions":[{"version":"0.5.0"}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
                format!(
                    r#"{{"download_url":"{url}","shasum":"{}"}}"#,
                    "a".repeat(64)
                ),
            )
            .transport_error(url, "no data received from downloads.example.test for 60s");
        let mut config = provider_config(SOURCE, None);
        config.name = PROVIDER_NAME.into();
        let github_http = FixtureGithubHttp::default();
        let github = GithubApi::new(&github_http, None);
        let error = {
            // This fixture tests caller ownership and Drop, not a stalled HTTPS
            // download end to end. The production HTTPS requirement prevents
            // using the plain-HTTP loopback stall server for that route.
            // init owns this lock and lends it to resolution. Keep that same
            // ownership boundary through the failure; no auto-locking test helper.
            let install_lock = ProviderInstallLock::acquire(&project_path).unwrap();
            let result = super::resolve_all_with_http(
                &user_dirs,
                &install_lock,
                &loading_configs(&[config]),
                LockMode::Normal,
                &http,
                &github,
            );
            let error = result.unwrap_err();
            let probe = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(project.path().join(".carina/provider-install.lock"))
                .unwrap();
            assert!(
                matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
                "the init caller must still hold its lock after resolution fails"
            );
            // Returning the error drops the caller-owned lock, as init's `?` does.
            error
        };
        ProviderInstallLock::on_blocking_acquire_for_test(|| panic!("install lock leaked"));
        let reacquired = ProviderInstallLock::acquire(&project_path)
            .expect("failed install must release its caller-owned project lock");
        ProviderInstallLock::on_blocking_acquire_for_test(|| {});
        drop(reacquired);
        let ResolveAllError::Other(error) = error else {
            panic!("unexpected typed resolution error: {error:?}");
        };
        assert!(
            http.requested_urls()
                .iter()
                .any(|requested| requested == url),
            "{error}"
        );
        assert!(
            error.contains(&format!("provider '{PROVIDER_NAME}'")),
            "{error}"
        );
        assert_eq!(error.matches(PROVIDER_NAME).count(), 1, "{error}");
        assert!(error.contains("downloads.example.test"), "{error}");
        assert!(error.contains("no data received"), "{error}");
        assert!(!error.contains("private-provider"), "{error}");
        assert!(!error.contains("token"), "{error}");
    }

    #[test]
    fn registry_discovery_redirect_is_fetch_failure_without_repin_remediation() {
        let user_dirs = carina_core::TestUserDirs::new();
        const DISCOVERY_URL: &str = "https://registry.carina-rs.dev/.well-known/carina.json";
        const REDIRECT_TARGET: &str =
            "https://redirect.example.test/relocated-caring-discovery.json";

        let dir = tempfile::tempdir().unwrap();
        let mut lock_file = LockFile::default();
        let api_base_url = "https://registry.carina-rs.dev/v1/providers/";
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(r#"{"providers.v1":"/v1/providers/"}"#, api_base_url),
        )
        .unwrap();

        let redirected_http = registry_http_with_discovery(
            "{\n  \"providers.v1\": \"/v1/providers/\"\n}\n",
            api_base_url,
        )
        .redirect(DISCOVERY_URL, 302, REDIRECT_TARGET)
        .json(
            REDIRECT_TARGET,
            "{\n  \"providers.v1\": \"/v1/providers/\"\n}\n",
        );
        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &redirected_http,
        )
        .unwrap_err();

        assert!(error.contains("redirect status 302"), "{error}");
        assert!(!error.contains("pin mismatch"), "{error}");
        assert!(
            !error.contains("carina providers repin-discovery"),
            "{error}"
        );
        assert!(
            !redirected_http.was_requested(REDIRECT_TARGET),
            "the discovery client followed the redirect to {REDIRECT_TARGET}"
        );
    }

    #[test]
    fn registry_discovery_pin_compares_resolved_values_by_bytes() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let mut lock_file = LockFile::default();

        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(
                r#"{"providers.v1":"/v1/providers/"}"#,
                "https://registry.carina-rs.dev/v1/providers/",
            ),
        )
        .unwrap();

        let error = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &registry_http_with_discovery(
                r#"{"providers.v1":"/v1/%70roviders/"}"#,
                "https://registry.carina-rs.dev/v1/%70roviders/",
            ),
        )
        .unwrap_err();

        assert!(
            error.contains("pinned discovery values mismatch"),
            "{error}"
        );
        assert!(
            error.contains("pinned providers.v1 was https://registry.carina-rs.dev/v1/providers/"),
            "{error}"
        );
        assert!(
            error.contains(
                "resolved providers.v1 is https://registry.carina-rs.dev/v1/%70roviders/"
            ),
            "{error}"
        );
    }

    #[test]
    fn registry_revision_resolves_to_version_download_and_records_revision_lock() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry revision wasm bytes";
        let shasum = sha256_bytes(body);
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1.aaa","protocols":["1"]},{"version":"0.0.0-main.10.bbb","protocols":["1"]},{"version":"0.5.0","protocols":["1"]},{"version":"0.0.0-dev.2.ccc","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/revisions/main/download",
                &format!(
                    r#"{{
                        "version":"0.0.0-main.10.bbb",
                        "protocols":["1"],
                        "filename":"carina-provider-aws-v0.0.0-main.10.bbb.wasm",
                        "download_url":"https://downloads.example.test/aws-main.wasm",
                        "shasum":"{shasum}",
                        "shasum_authored_by":"registry"
                    }}"#
                ),
            )
            .bytes("https://downloads.example.test/aws-main.wasm", body)
            .downloadable_bytes("https://downloads.example.test/aws-main.wasm", body);
        let config = ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "aws".into(),
            source: Some("carina-rs/aws".parse().unwrap()),
            version: None,
            revision: Some("main".into()),
            attributes: Default::default(),
            default_tags: Default::default(),
            unresolved_attributes: Default::default(),
            binding: None,
        };

        let path = resolve_single_config_with_http(
            &user_dirs,
            dir.path(),
            &config.loading_projection(),
            &http,
        )
        .unwrap();

        assert_eq!(fs::read(path.as_path()).unwrap(), body);
        assert!(http.was_requested("/.well-known/carina.json"));
        assert!(http.was_requested("/v1/providers/carina-rs/aws/versions"));
        assert!(http.was_requested("/revisions/main/download"));
        assert!(!http.was_requested("/0.0.0-main.10.bbb/download"));

        let lock = load_lock_file_for_test(&dir.path().join("carina-providers.lock"))
            .unwrap()
            .unwrap();
        let entry = lock.find_by_source("carina-rs/aws").unwrap();
        assert_eq!(entry.sha256, shasum);
        assert!(entry.registry.is_some());
        assert_eq!(
            entry.kind,
            LockEntryKind::RegistryRevision {
                source: registry_source("carina-rs/aws"),
                revision: "main".into(),
                version: "0.0.0-main.10.bbb".into(),
            }
        );
    }

    #[test]
    fn registry_revision_upgrade_re_resolves_newer_branch_prerelease() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let old_body = b"old registry revision wasm bytes";
        let old_shasum = sha256_bytes(old_body);
        let new_body = b"new registry revision wasm bytes";
        let new_shasum = sha256_bytes(new_body);
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::RegistryRevision {
                    source: registry_source("carina-rs/aws"),
                    revision: "main".into(),
                    version: "0.0.0-main.1.aaa".into(),
                },
                sha256: old_shasum,
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: RegistrySignatureProtection::NotRequired,
                    transparency_log_present: false,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        lock.save(&dir.path().join("carina-providers.lock"))
            .unwrap();
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1.aaa","protocols":["1"]},{"version":"0.0.0-main.10.bbb","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/revisions/main/download",
                &format!(
                    r#"{{"version":"0.0.0-main.10.bbb","protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws-main-10.wasm","shasum":"{new_shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .bytes("https://downloads.example.test/aws-main-10.wasm", new_body)
            .downloadable_bytes("https://downloads.example.test/aws-main-10.wasm", new_body);
        let config = ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "aws".into(),
            source: Some("carina-rs/aws".parse().unwrap()),
            version: None,
            revision: Some("main".into()),
            attributes: Default::default(),
            default_tags: Default::default(),
            unresolved_attributes: Default::default(),
            binding: None,
        };

        let resolved = resolve_all_with_http(
            &user_dirs,
            dir.path(),
            &loading_configs(&[config]),
            LockMode::Upgrade,
            &http,
        )
        .unwrap();

        assert_eq!(
            fs::read(resolved.get("aws").unwrap().as_path()).unwrap(),
            new_body
        );
        assert!(http.was_requested("/v1/providers/carina-rs/aws/versions"));
        assert!(http.was_requested("/revisions/main/download"));
        let lock = load_lock_file_for_test(&dir.path().join("carina-providers.lock"))
            .unwrap()
            .unwrap();
        assert_eq!(
            lock.find_by_source("carina-rs/aws").unwrap().kind,
            LockEntryKind::RegistryRevision {
                source: registry_source("carina-rs/aws"),
                revision: "main".into(),
                version: "0.0.0-main.10.bbb".into(),
            }
        );
    }

    #[test]
    fn registry_revision_reinit_reuses_locked_version_without_reselecting() {
        let user_dirs = carina_core::TestUserDirs::new();
        for mode in [LockMode::Normal, LockMode::Locked] {
            let dir = tempfile::tempdir().unwrap();
            let body = b"locked registry revision wasm bytes";
            let shasum = sha256_bytes(body);
            let mut lock = LockFile::default();
            lock.upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::RegistryRevision {
                        source: registry_source("carina-rs/aws"),
                        revision: "main".into(),
                        version: "0.0.0-main.1.aaa".into(),
                    },
                    sha256: shasum.clone(),
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: RegistrySignatureProtection::NotRequired,
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();
            lock.save(&dir.path().join("carina-providers.lock"))
                .unwrap();
            let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1.aaa","protocols":["1"]},{"version":"0.0.0-main.10.bbb","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.0.0-main.1.aaa/download",
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws-main-1.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .bytes("https://downloads.example.test/aws-main-1.wasm", body)
            .downloadable_bytes("https://downloads.example.test/aws-main-1.wasm", body);
            let config = ProviderConfig::<carina_core::resource::NoPlaceholder> {
                name: "aws".into(),
                source: Some("carina-rs/aws".parse().unwrap()),
                version: None,
                revision: Some("main".into()),
                attributes: Default::default(),
                default_tags: Default::default(),
                unresolved_attributes: Default::default(),
                binding: None,
            };

            let resolved = resolve_all_with_http(
                &user_dirs,
                dir.path(),
                &loading_configs(&[config]),
                mode,
                &http,
            )
            .unwrap();

            assert_eq!(
                fs::read(resolved.get("aws").unwrap().as_path()).unwrap(),
                body
            );
            assert!(http.was_requested("/v1/providers/carina-rs/aws/0.0.0-main.1.aaa/download"));
            assert!(!http.was_requested("/revisions/main/download"));
            assert!(!http.was_requested("/v1/providers/carina-rs/aws/0.0.0-main.10.bbb/download"));
        }
    }

    #[test]
    fn registry_revision_reinit_refuses_changed_shasum_for_locked_version() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let locked_shasum = sha256_bytes(b"locked registry revision wasm bytes");
        let replacement_body = b"replacement registry revision wasm bytes";
        let replacement_shasum = sha256_bytes(replacement_body);
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::RegistryRevision {
                    source: registry_source("carina-rs/aws"),
                    revision: "main".into(),
                    version: "0.0.0-main.1.aaa".into(),
                },
                sha256: locked_shasum.clone(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: RegistrySignatureProtection::NotRequired,
                    transparency_log_present: false,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        lock.save(&provider_lock_path(dir.path())).unwrap();
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                REGISTRY_VERSIONS_URL,
                r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1.aaa","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.0.0-main.1.aaa/download",
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/replacement.wasm","shasum":"{replacement_shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .bytes(
                "https://downloads.example.test/replacement.wasm",
                replacement_body,
            )
            .downloadable_bytes(
                "https://downloads.example.test/replacement.wasm",
                replacement_body,
            );
        let config = ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "aws".into(),
            source: Some("carina-rs/aws".parse().unwrap()),
            version: None,
            revision: Some("main".into()),
            attributes: Default::default(),
            default_tags: Default::default(),
            unresolved_attributes: Default::default(),
            binding: None,
        };

        let error = resolve_all_with_http(
            &user_dirs,
            dir.path(),
            &loading_configs(&[config]),
            LockMode::Normal,
            &http,
        )
        .expect_err("the locked version's registry shasum must remain pinned");

        assert!(error.contains("registry shasum pin mismatch"), "{error}");
        assert!(error.contains(&locked_shasum), "{error}");
        assert!(error.contains(&replacement_shasum), "{error}");
        assert!(!http.was_requested("https://downloads.example.test/replacement.wasm"));
    }

    #[test]
    fn registry_revision_upgrade_refuses_a_stale_unsigned_branch_response() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"locked registry revision wasm bytes";
        let shasum = sha256_bytes(body);
        let mut lock = LockFile::default();
        lock.upsert_registry(
            LockEntry {
                name: "aws".into(),
                kind: LockEntryKind::RegistryRevision {
                    source: registry_source("carina-rs/aws"),
                    revision: "main".into(),
                    version: "0.0.0-main.1.aaa".into(),
                },
                sha256: shasum.clone(),
                registry: Some(RegistryLock {
                    resolved_hostname: "registry.carina-rs.dev".into(),
                    sequence: RegistrySequence::Present(7),
                    sequence_anchor: RegistrySequenceAnchor::Established(7),
                    valid_until_present: true,
                    yanked_versions: YankedRegistryVersions::default(),
                    signature: RegistrySignatureProtection::NotRequired,
                    transparency_log_present: false,
                }),
            },
            registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
        )
        .unwrap();
        lock.save(&dir.path().join("carina-providers.lock"))
            .unwrap();
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":8,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.0.0-main.1.aaa","protocols":["1"]},{"version":"0.0.0-main.10.bbb","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/revisions/main/download",
                &format!(
                    r#"{{"version":"0.0.0-main.1.aaa","protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws-main-1.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .bytes("https://downloads.example.test/aws-main-1.wasm", body)
            .downloadable_bytes("https://downloads.example.test/aws-main-1.wasm", body);
        let config = ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "aws".into(),
            source: Some("carina-rs/aws".parse().unwrap()),
            version: None,
            revision: Some("main".into()),
            attributes: Default::default(),
            default_tags: Default::default(),
            unresolved_attributes: Default::default(),
            binding: None,
        };

        let error = resolve_all_with_http(
            &user_dirs,
            dir.path(),
            &loading_configs(&[config]),
            LockMode::Upgrade,
            &http,
        )
        .expect_err("an unsigned branch response must return the highest listed build");

        assert!(error.contains("highest listed build"), "{error}");
        assert!(http.was_requested("/revisions/main/download"));
    }

    #[test]
    fn registry_source_rejects_wasm_when_registry_shasum_mismatches() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let http = registry_http(
            b"tampered wasm bytes",
            &sha256_bytes(b"expected wasm bytes"),
        );
        let mut lock_file = LockFile::default();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(
            err.to_lowercase().contains("sha256"),
            "mismatch must fail closed before lock/cache use: {err}"
        );
        assert!(
            lock_file.find_by_source("carina-rs/aws").is_none(),
            "mismatched bytes must not be pinned"
        );
    }

    #[test]
    fn registry_source_removes_cached_wasm_when_registry_shasum_mismatches() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let body = b"expected wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum);
        let mut lock_file = LockFile::default();
        let signature = signed_fixture_pin();
        let verified_signer = verified_signer(
            SIGNED_FIXTURE_IDENTITY,
            SIGNED_FIXTURE_ISSUER,
            "260157389",
            "123",
            "refs/heads/main",
            "https://github.com/carina-rs/carina-provider-aws/.github/workflows/ci.yml",
        );
        record_verified_registry_origin_download(
            &user_dirs,
            &source_key("carina-rs/aws"),
            "https://downloads.example.test/aws.wasm",
            &shasum,
            &signature,
            &verified_signer,
        )
        .unwrap();
        let cached_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &source_key("carina-rs/aws"),
            "0.5.0",
        );
        fs::create_dir_all(cached_path.parent().unwrap()).unwrap();
        fs::write(&cached_path, b"stale cached wasm bytes").unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();

        assert!(err.to_lowercase().contains("sha256"), "{err}");
        assert!(
            !cached_path.exists(),
            "bad cached WASM must be removed so the next run can re-download"
        );
        assert!(
            lock_file.find_by_source("carina-rs/aws").is_none(),
            "mismatched cached bytes must not be pinned"
        );
    }

    #[test]
    fn registry_source_rejects_lower_sequence_than_lock_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":6,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .bytes("https://downloads.example.test/aws.wasm", body);
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: RegistrySignatureProtection::NotRequired,
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("sequence"), "{err}");
        assert!(
            err.contains(&format!(
                "`carina providers re-bootstrap carina-rs/aws {}`",
                dir.path().display()
            )),
            "{err}"
        );

        lock_file
            .prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .expect("re-bootstrap must make the lower sequence first contact");
    }

    #[test]
    fn registry_source_rejects_missing_previously_present_sequence() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
            r#"{"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: false,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: RegistrySignatureProtection::NotRequired,
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("sequence"), "{err}");
        assert!(
            err.contains(&format!(
                "`carina providers re-bootstrap carina-rs/aws {}`",
                dir.path().display()
            )),
            "{err}"
        );

        lock_file
            .prepare_registry_rebootstrap("carina-rs/aws")
            .unwrap()
            .commit()
            .unwrap();
        resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .expect("re-bootstrap must make the missing sequence first contact");
    }

    #[test]
    fn registry_source_rejects_missing_previously_present_valid_until() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
            r#"{"sequence":7,"versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: RegistrySignatureProtection::NotRequired,
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("valid_until"), "{err}");
    }

    #[test]
    fn registry_source_rejects_absurd_sequence_fast_forward() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
            r#"{"sequence":1000000008,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: RegistrySignatureProtection::NotRequired,
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("sequence fast-forward"), "{err}");
        assert!(
            err.contains(&format!(
                "`carina providers re-bootstrap carina-rs/aws {}`",
                dir.path().display()
            )),
            "{err}"
        );
    }

    #[test]
    fn registry_source_rejects_missing_previously_present_signature() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
            &format!(
                r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#
            ),
        );
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: signed_fixture_pin(),
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(
            err.contains(
                "the resolved version of carina-rs/aws has no registry signature, but carina-providers.lock records signatures as required for this provider"
            ),
            "{err}"
        );
        assert!(
            err.contains("downgrades from signed to unsigned versions are refused"),
            "{err}"
        );
        assert!(
            err.contains("No sanctioned recovery operation clears this refusal."),
            "{err}"
        );
        assert!(!err.contains("carina providers repin-identity"), "{err}");
    }

    #[test]
    fn registry_source_rejects_signature_downgrade_across_version_change() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let old_body = b"old registry wasm bytes";
        let old_shasum = sha256_bytes(old_body);
        let new_body = b"new registry wasm bytes";
        let new_shasum = sha256_bytes(new_body);
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.6.0","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.6.0/download",
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws-0.6.0.wasm","shasum":"{new_shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .bytes("https://downloads.example.test/aws-0.6.0.wasm", new_body)
            .downloadable_bytes("https://downloads.example.test/aws-0.6.0.wasm", new_body);
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: old_shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: signed_fixture_pin(),
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.6.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("signature"), "{err}");
    }

    #[test]
    fn registry_source_rejects_signature_downgrade_across_default_host_spellings() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let old_body = b"old registry wasm bytes";
        let old_shasum = sha256_bytes(old_body);
        let new_body = b"new registry wasm bytes";
        let new_shasum = sha256_bytes(new_body);
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]},{"version":"0.6.0","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.6.0/download",
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws-0.6.0.wasm","shasum":"{new_shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .downloadable_bytes("https://downloads.example.test/aws-0.6.0.wasm", new_body);
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: old_shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: signed_fixture_pin(),
                        transparency_log_present: false,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("registry.carina-rs.dev/carina-rs/aws"),
            "0.6.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("signature"), "{err}");
    }

    #[test]
    fn registry_source_migrates_existing_explicit_default_host_lock_entry() {
        let mut lock_file = LockFile::default();
        lock_file.upsert(version_entry(
            "registry.carina-rs.dev/carina-rs/aws",
            "0.5.0",
        ));

        assert!(
            lock_file.find_by_source("carina-rs/aws").is_some(),
            "bare default-host spelling must find old explicit-default lock entries"
        );

        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::Version {
                source: registry_source("carina-rs/aws"),
                version: "0.6.0".into(),
                constraint: None,
            },
            sha256: "def".into(),
            registry: None,
        });

        assert_eq!(lock_file.provider.len(), 1);
        assert_eq!(lock_file.provider[0].source(), "carina-rs/aws");
    }

    #[test]
    fn registry_default_host_install_and_find_share_canonical_cache_path() {
        let user_dirs = carina_core::TestUserDirs::new();
        for (installed_source, requested_source) in [
            ("registry.carina-rs.dev/carina-rs/aws", "carina-rs/aws"),
            ("carina-rs/aws", "registry.carina-rs.dev/carina-rs/aws"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let body = format!("registry wasm bytes for {installed_source}");
            let shasum = sha256_bytes(body.as_bytes());
            let http = registry_http(body.as_bytes(), &shasum);
            let mut lock_file = LockFile::default();

            let installed_path = resolve_provider_with_http(
                &user_dirs,
                dir.path(),
                &provider_source(installed_source),
                "0.5.0",
                "aws",
                &mut lock_file,
                &http,
            )
            .unwrap();
            lock_file
                .save(&dir.path().join("carina-providers.lock"))
                .unwrap();

            let found_path = find_installed_provider(
                &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
                &provider_config(requested_source, None).loading_projection(),
            )
            .unwrap();

            assert_eq!(found_path.path().as_path(), installed_path.as_path());
            assert_eq!(
                installed_path.as_path(),
                cache_path_wasm(
                    &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
                    &source_key("carina-rs/aws"),
                    "0.5.0"
                )
                .as_path()
            );
            assert_eq!(lock_file.provider.len(), 1);
            assert_eq!(lock_file.provider[0].source(), "carina-rs/aws");
        }
    }

    #[test]
    fn registry_default_host_resolve_single_writes_constraint_to_canonical_entry() {
        let user_dirs = carina_core::TestUserDirs::new();
        for (installed_source, requested_source) in [
            ("registry.carina-rs.dev/carina-rs/aws", "carina-rs/aws"),
            ("carina-rs/aws", "registry.carina-rs.dev/carina-rs/aws"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let body = format!("registry wasm bytes for {installed_source}");
            let shasum = sha256_bytes(body.as_bytes());
            let http = registry_http(body.as_bytes(), &shasum);
            let mut lock_file = LockFile::default();

            let installed_path = resolve_provider_with_http(
                &user_dirs,
                dir.path(),
                &provider_source(installed_source),
                "0.5.0",
                "aws",
                &mut lock_file,
                &http,
            )
            .unwrap();
            lock_file
                .save(&dir.path().join("carina-providers.lock"))
                .unwrap();

            let resolved_path = resolve_single_config_with_http(
                &user_dirs,
                dir.path(),
                &versioned_config(requested_source, "~0.5.0").loading_projection(),
                &http,
            )
            .unwrap();
            let saved_lock = load_lock_file_for_test(&dir.path().join("carina-providers.lock"))
                .unwrap()
                .unwrap();

            assert_eq!(resolved_path, installed_path);
            assert_eq!(saved_lock.provider.len(), 1);
            assert_eq!(saved_lock.provider[0].source(), "carina-rs/aws");
            assert!(
                matches!(
                    &saved_lock.provider[0].kind,
                    LockEntryKind::Version { constraint: Some(constraint), .. }
                        if constraint == "~0.5.0"
                ),
                "constraint must be written back through the canonical source"
            );
        }
    }

    #[test]
    fn registry_default_host_resolve_all_writes_constraint_to_canonical_entry() {
        let user_dirs = carina_core::TestUserDirs::new();
        for (installed_source, requested_source) in [
            ("registry.carina-rs.dev/carina-rs/aws", "carina-rs/aws"),
            ("carina-rs/aws", "registry.carina-rs.dev/carina-rs/aws"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let body = format!("registry wasm bytes for {installed_source}");
            let shasum = sha256_bytes(body.as_bytes());
            let http = registry_http(body.as_bytes(), &shasum);
            let mut lock_file = LockFile::default();

            let installed_path = resolve_provider_with_http(
                &user_dirs,
                dir.path(),
                &provider_source(installed_source),
                "0.5.0",
                "aws",
                &mut lock_file,
                &http,
            )
            .unwrap();
            lock_file
                .save(&dir.path().join("carina-providers.lock"))
                .unwrap();

            let resolved = resolve_all_with_http(
                &user_dirs,
                dir.path(),
                &loading_configs(&[versioned_config(requested_source, "~0.5.0")]),
                LockMode::Normal,
                &http,
            )
            .unwrap();
            let saved_lock = load_lock_file_for_test(&dir.path().join("carina-providers.lock"))
                .unwrap()
                .unwrap();

            assert_eq!(resolved.get("awscc"), Some(&installed_path));
            assert_eq!(saved_lock.provider.len(), 1);
            assert_eq!(saved_lock.provider[0].source(), "carina-rs/aws");
            assert!(
                matches!(
                    &saved_lock.provider[0].kind,
                    LockEntryKind::Version { constraint: Some(constraint), .. }
                        if constraint == "~0.5.0"
                ),
                "constraint must be written back through the canonical source"
            );
        }
    }

    #[test]
    fn registry_source_rejects_missing_previously_present_transparency_log() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
            &format!(
                r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/aws.wasm","shasum":"{shasum}","shasum_authored_by":"registry","signature":{{"type":"sigstore-bundle","certificate_identity":"identity","certificate_oidc_issuer":"issuer","bundle_url":"https://downloads.example.test/bundle.sigstore.json"}}}}"#
            ),
        );
        let mut lock_file = LockFile::default();
        lock_file
            .upsert_registry(
                LockEntry {
                    name: "aws".into(),
                    kind: LockEntryKind::Version {
                        source: registry_source("carina-rs/aws"),
                        version: "0.5.0".into(),
                        constraint: None,
                    },
                    sha256: shasum,
                    registry: Some(RegistryLock {
                        resolved_hostname: "registry.carina-rs.dev".into(),
                        sequence: RegistrySequence::Present(7),
                        sequence_anchor: RegistrySequenceAnchor::Established(7),
                        valid_until_present: true,
                        yanked_versions: YankedRegistryVersions::default(),
                        signature: signature_pin("identity", "issuer"),
                        transparency_log_present: true,
                    }),
                },
                registry_host_lock("https://registry.carina-rs.dev/v1/providers/"),
            )
            .unwrap();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("transparency_log"), "{err}");
    }

    #[test]
    fn registry_source_rejects_expired_valid_until() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = b"registry wasm bytes";
        let shasum = sha256_bytes(body);
        let http = registry_http(body, &shasum).json(
            "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
            r#"{"sequence":7,"valid_until":"2000-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
        );
        let mut lock_file = LockFile::default();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("valid_until"), "{err}");
    }

    #[test]
    fn registry_source_rejects_default_discovery_cross_origin_base() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let http = FakeRegistryHttp::default().json(
            "https://registry.carina-rs.dev/.well-known/carina.json",
            r#"{"providers.v1":"https://evil.example.test/v1/providers/"}"#,
        );
        let mut lock_file = LockFile::default();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("cross-origin"), "{err}");
    }

    #[test]
    fn registry_source_rejects_non_default_protocol_relative_cross_origin_base() {
        let error = resolve_api_base_url_for_host("registry.example.test", "//evil.test/a/")
            .expect_err("a discovery document must not relocate any registry across origins");

        assert_eq!(
            error,
            "registry discovery returned cross-origin providers.v1: //evil.test/a/"
        );
    }

    /// RFC 3986 resolves a directory-relative reference beneath `/.well-known/`.
    /// Registries that intend an origin-rooted API base should publish a rooted
    /// reference such as `/v1/providers/` instead.
    #[test]
    fn registry_discovery_resolves_references_against_the_original_well_known_url() {
        assert_eq!(
            resolve_api_base_url_for_host("registry.example.test", "v1/providers/").unwrap(),
            "https://registry.example.test/.well-known/v1/providers/"
        );
        assert_eq!(
            resolve_api_base_url_for_host("registry.example.test", "../v1/providers/").unwrap(),
            "https://registry.example.test/v1/providers/"
        );
    }

    #[test]
    fn registry_discovery_rejects_empty_query_or_fragment_only_api_base() {
        for providers_v1 in ["", "?version=1", "#fragment"] {
            let error = resolve_api_base_url_for_host("registry.example.test", providers_v1)
                .expect_err("the discovery document itself cannot be an API base");

            assert!(error.contains("discovery document"), "{error}");
        }
    }

    #[test]
    fn registry_discovery_rejects_api_base_with_query_or_fragment() {
        for providers_v1 in ["/v1/providers/?token=abc", "/v1/providers/#fragment"] {
            let error = resolve_api_base_url_for_host("registry.example.test", providers_v1)
                .expect_err("an API base cannot carry a query or fragment");

            assert!(error.contains("query or fragment"), "{error}");
        }
    }

    #[test]
    fn registry_discovery_rejects_api_base_with_userinfo() {
        let error = resolve_api_base_url_for_host(
            "registry.example.test",
            "https://user:pass@registry.example.test/v1/providers/",
        )
        .expect_err("an API base cannot carry credentials");

        assert!(error.contains("userinfo"), "{error}");
        assert!(!error.contains("user:pass"), "{error}");
    }

    #[test]
    fn registry_discovery_rejects_hostname_with_url_components() {
        for hostname in [
            "registry.example.test?x",
            "registry.example.test#fragment",
            "registry.example.test/path",
            "user@registry.example.test",
            "https://registry.example.test",
        ] {
            let error = resolve_api_base_url_for_host(hostname, "/v1/providers/")
                .expect_err("a registry hostname must not carry URL components");

            assert!(error.contains("invalid registry hostname"), "{error}");
        }
    }

    #[test]
    fn registry_discovery_rejects_discovery_document_as_api_base() {
        let error = resolve_api_base_url_for_host(
            "registry.example.test",
            "https://registry.example.test/.well-known/carina.json",
        )
        .expect_err("the discovery document itself cannot be an API base");

        assert!(error.contains("discovery document"), "{error}");
    }

    #[test]
    fn registry_discovery_normalizes_api_base_trailing_slash_before_pinning() {
        let without_slash =
            resolve_api_base_url_for_host("registry.example.test", "/v1/providers").unwrap();
        let with_slash =
            resolve_api_base_url_for_host("registry.example.test", "/v1/providers/").unwrap();

        assert_eq!(without_slash, with_slash);
        assert_eq!(with_slash, "https://registry.example.test/v1/providers/");
    }

    #[test]
    fn registry_source_treats_hostname_case_insensitively() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let http = FakeRegistryHttp::default().json(
            "https://registry.carina-rs.dev/.well-known/carina.json",
            r#"{"providers.v1":"https://evil.example.test/v1/providers/"}"#,
        );
        let mut lock_file = LockFile::default();

        let err = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("Registry.Carina-RS.dev/carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .unwrap_err();
        assert!(err.contains("cross-origin"), "{err}");
    }

    #[test]
    fn registry_source_streams_large_wasm_instead_of_using_capped_get() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let body = vec![b'w'; 10 * 1024 * 1024 + 1];
        let shasum = sha256_bytes(&body);
        let http = FakeRegistryHttp::default()
            .json(
                "https://registry.carina-rs.dev/.well-known/carina.json",
                r#"{"providers.v1":"/v1/providers/"}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/versions",
                r#"{"sequence":7,"valid_until":"2999-01-01T00:00:00Z","versions":[{"version":"0.5.0","protocols":["1"]}]}"#,
            )
            .json(
                "https://registry.carina-rs.dev/v1/providers/carina-rs/aws/0.5.0/download",
                &format!(
                    r#"{{"protocols":["1"],"filename":"aws.wasm","download_url":"https://downloads.example.test/large-aws.wasm","shasum":"{shasum}","shasum_authored_by":"registry"}}"#
                ),
            )
            .downloadable_bytes("https://downloads.example.test/large-aws.wasm", &body);
        let mut lock_file = LockFile::default();

        let path = resolve_provider_with_http(
            &user_dirs,
            dir.path(),
            &provider_source("carina-rs/aws"),
            "0.5.0",
            "aws",
            &mut lock_file,
            &http,
        )
        .expect("registry WASM download should stream to disk instead of using capped get");

        assert_eq!(
            sha256_file(&carina_core::paths::ResolvedPath::new(path.as_path()).unwrap()).unwrap(),
            shasum
        );
        assert_eq!(
            fs::metadata(path.as_path()).unwrap().len(),
            body.len() as u64
        );
    }

    #[test]
    fn github_release_lock_reinstall_uses_pinned_asset_id_without_listing() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/acme/widget";
        let version = "0.1.0";
        let tag = ReleaseTag::from_lock("0.1.0".into());
        let bytes = b"recorded-tag provider";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "widget".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag,
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let release_url = github_release_by_tag_url(source, "0.1.0");
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"0.1.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(&asset_url, bytes);
        let github = GithubApi::new(&github_http, None);

        let resolved = resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[versioned_config(source, "^0.1")]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();

        assert_eq!(fs::read(resolved["awscc"].as_path()).unwrap(), bytes);
        assert_eq!(
            github_http
                .requests()
                .iter()
                .map(|request| request.url())
                .collect::<Vec<_>>(),
            [release_url, asset_url]
        );
        assert_eq!(
            github_http.requests()[1].accept(),
            "application/octet-stream"
        );
        assert_eq!(github_http.requests()[1].authorization(), None);
    }

    #[test]
    fn github_release_lock_rejects_asset_from_another_release_without_writes() {
        assert_locked_github_release_rejected_without_writes(
            serde_json::json!({
                "tag_name": "v0.1.0",
                "draft": false,
                "prerelease": false,
                "assets": [{"name": "provider.wasm", "id": 7}],
            }),
            "does not contain locked asset id 42",
        );
    }

    #[test]
    fn github_release_lock_rejects_prerelease_for_stable_version_without_writes() {
        assert_locked_github_release_rejected_without_writes(
            serde_json::json!({
                "tag_name": "v0.1.0",
                "draft": false,
                "prerelease": true,
                "assets": [{"name": "provider.wasm", "id": 42}],
            }),
            "is marked as a prerelease but locked version 0.1.0 is not a prerelease",
        );
    }

    #[test]
    fn github_release_lock_rejects_non_wasm_asset_without_writes() {
        assert_locked_github_release_rejected_without_writes(
            serde_json::json!({
                "tag_name": "v0.1.0",
                "draft": false,
                "prerelease": false,
                "assets": [
                    {"name": "provider.wasm", "id": 7},
                    {"name": "checksums.txt", "id": 42}
                ],
            }),
            "locked asset id 42 is not the release's selected .wasm asset id 7",
        );
    }

    #[test]
    fn github_release_lock_rejects_draft_release_without_writes() {
        assert_locked_github_release_rejected_without_writes(
            serde_json::json!({
                "tag_name": "v0.1.0",
                "draft": true,
                "prerelease": false,
                "assets": [{"name": "provider.wasm", "id": 42}],
            }),
            "GitHub release 'v0.1.0' is a draft",
        );
    }

    #[test]
    fn github_release_lock_accepts_verified_asset_and_writes_trust_record() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let tag = "v0.1.0";
        let bytes = b"verified locked provider";
        let sha256 = sha256_bytes(bytes);
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(tag.into()),
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: sha256.clone(),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let release_url = github_release_by_tag_url(source, tag);
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"v0.1.0","draft":false,"prerelease":false,"assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(&asset_url, bytes);
        let github = GithubApi::new(&github_http, None);

        let resolved = resolve_all_with_github(
            &user_dirs,
            project.path(),
            &loading_configs(&[versioned_config(source, "^0.1")]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();

        assert_eq!(fs::read(resolved["awscc"].as_path()).unwrap(), bytes);
        assert!(
            load_user_verified_identity(&user_dirs, &sha256, &source_key(source))
                .unwrap()
                .is_some(),
            "the verified origin download must write a user trust record"
        );
        assert_eq!(github_http.requested_urls(), [release_url, asset_url]);
    }

    #[test]
    fn github_direct_crn_revision_rejects_injection_before_request() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source = "github.com/acme/widget";
        let github_http = FixtureGithubHttp::default();
        let github = GithubApi::new(&github_http, Some("token"));

        for revision in ["%2e%2e", "..", "/", "?", "#", "%2F", " ", ""] {
            let error = resolve_all_with_github(
                &user_dirs,
                project.path(),
                &loading_configs(&[provider_config(source, Some(revision))]),
                LockMode::Normal,
                &FixtureRegistryHttp::default(),
                &github,
            )
            .expect_err("an invalid .crn revision must be rejected");

            assert!(
                error.contains("invalid GitHub git ref"),
                "{revision}: {error}"
            );
        }
        assert!(github_http.requests().is_empty());
    }

    #[test]
    fn authenticated_github_release_lock_reinstall_uses_only_pinned_asset_id() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/acme/widget";
        let version = "0.1.0";
        let tag = ReleaseTag::from_lock("v0.1.0".into());
        let bytes = b"private locked provider";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag,
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let release_url = github_release_by_tag_url(source, "v0.1.0");
        let asset_url = "https://api.github.com/repos/acme/widget/releases/assets/42";
        let github_http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"v0.1.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(asset_url, bytes);
        let tokens = CountingGithubTokenProvider {
            calls: AtomicUsize::new(0),
        };
        let github = GithubApi::with_token_provider(&github_http, &tokens);

        resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[versioned_config(source, "^0.1")]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();

        assert_eq!(
            github_http
                .requests()
                .iter()
                .map(|request| request.url())
                .collect::<Vec<_>>(),
            [release_url, asset_url.to_string()]
        );
        assert_eq!(
            github_http.requests()[0].authorization(),
            Some("Bearer lazy-production-token")
        );
        assert_eq!(
            github_http.requests()[1].authorization(),
            Some("Bearer lazy-production-token")
        );
        assert_eq!(tokens.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn production_resolve_loop_does_not_resolve_token_for_locked_cache_hit() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/acme/widget";
        let version = "0.1.0";
        let bytes = b"already cached and pinned";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock("v0.1.0".into()),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, bytes).unwrap();
        record_test_github_origin_download(
            &user_dirs,
            &source_key(source),
            &sha256_bytes(bytes),
            None,
        )
        .unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let github_http = FixtureGithubHttp::default();
        let tokens = CountingGithubTokenProvider {
            calls: AtomicUsize::new(0),
        };
        let github = GithubApi::with_token_provider(&github_http, &tokens);

        super::resolve_all_with_http(
            &user_dirs,
            &install_lock,
            &[provider_config(source, None).loading_projection()],
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();

        assert_eq!(tokens.calls.load(Ordering::SeqCst), 0);
        assert!(github_http.requests().is_empty());
    }

    #[test]
    fn latest_github_release_downloads_single_wasm_asset_by_id() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/acme/widget";
        let latest_url = "https://api.github.com/repos/acme/widget/releases/latest";
        let asset_url = "https://api.github.com/repos/acme/widget/releases/assets/77";
        let github_http = FixtureGithubHttp::default()
            .json(
                latest_url,
                r#"{"tag_name":"v0.2.0","assets":[{"name":"release-output.wasm","id":77}]}"#,
            )
            .bytes(asset_url, b"latest provider");
        let github = GithubApi::new(&github_http, None);

        let resolved = resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[provider_config(source, None)]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();

        assert_eq!(
            fs::read(resolved["awscc"].as_path()).unwrap(),
            b"latest provider"
        );
        assert_eq!(
            github_http
                .requests()
                .iter()
                .map(|request| request.url())
                .collect::<Vec<_>>(),
            [latest_url, asset_url]
        );
        let saved = load_lock_file_for_test(&provider_lock_path(project.path()))
            .unwrap()
            .unwrap();
        assert!(matches!(
            &saved.find_by_source(source).unwrap().kind,
            LockEntryKind::GithubRelease { source: _,
                version,
                tag,
                asset_id,
                constraint: None,
            } if version.to_string() == "0.2.0" && tag.as_str() == "v0.2.0" && asset_id.get() == 77
        ));
    }

    #[test]
    fn private_github_release_download_uses_authenticated_asset_api() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/acme/widget";
        let releases_url = "https://api.github.com/repos/acme/widget/releases?per_page=100";
        let asset_url = "https://api.github.com/repos/acme/widget/releases/assets/42";
        let github_http = FixtureGithubHttp::default()
            .json(
                releases_url,
                r#"[{"tag_name":"v0.1.0","assets":[{"name":"private-build.wasm","id":42}]}]"#,
            )
            .bytes(asset_url, b"private provider");
        let tokens = CountingGithubTokenProvider {
            calls: AtomicUsize::new(0),
        };
        let github = GithubApi::with_token_provider(&github_http, &tokens);

        let resolved = resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[versioned_config(source, "^0.1")]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();

        assert_eq!(
            fs::read(resolved["awscc"].as_path()).unwrap(),
            b"private provider"
        );
        let requests = github_http.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].accept(), "application/vnd.github+json");
        assert_eq!(
            requests[0].authorization(),
            Some("Bearer lazy-production-token")
        );
        assert_eq!(requests[1].url(), asset_url);
        assert_eq!(requests[1].accept(), "application/octet-stream");
        assert_eq!(
            requests[1].authorization(),
            Some("Bearer lazy-production-token")
        );
        assert_eq!(tokens.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn upgrade_cache_hit_records_the_newly_resolved_release_identity() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/acme/widget";
        let version = "1.0.0";
        let bytes = b"identical release bytes";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "widget".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock("v1.0.0".into()),
                asset_id: release_asset_id(111),
                constraint: Some("^1".into()),
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(project_wasm.parent().unwrap()).unwrap();
        fs::write(&project_wasm, bytes).unwrap();
        record_test_github_origin_download(
            &user_dirs,
            &source_key(source),
            &sha256_bytes(bytes),
            None,
        )
        .unwrap();
        let releases_url = "https://api.github.com/repos/acme/widget/releases?per_page=100";
        let github_http = FixtureGithubHttp::default().json(
            releases_url,
            r#"[{"tag_name":"1.0.0","assets":[{"name":"provider.wasm","id":222}]}]"#,
        );
        let github = GithubApi::new(&github_http, None);

        resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[versioned_config(source, "^1")]),
            LockMode::Upgrade,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();

        let saved = load_lock_file_for_test(&provider_lock_path(project.path()))
            .unwrap()
            .unwrap();
        assert!(matches!(
            &saved.find_by_source(source).unwrap().kind,
            LockEntryKind::GithubRelease { source: _,
                version: saved_version,
                tag,
                asset_id,
                constraint: Some(constraint),
            } if saved_version.to_string() == version && tag.as_str() == "1.0.0" && asset_id.get() == 222 && constraint == "^1"
        ));
        assert_eq!(
            github_http
                .requests()
                .iter()
                .map(|request| request.url())
                .collect::<Vec<_>>(),
            [releases_url],
            "a verified project-cache hit must not redownload identical bytes"
        );
    }

    #[test]
    fn reuploaded_asset_for_locked_version_keeps_checksum_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/acme/widget";
        let locked_bytes = b"original release bytes";
        let changed_bytes = b"reuploaded different bytes";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse("0.1.0").unwrap(),
                tag: ReleaseTag::from_lock("v0.1.0".into()),
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: sha256_bytes(locked_bytes),
            registry: None,
        });
        let lock_path = provider_lock_path(project.path());
        lock.save(&lock_path).unwrap();
        let lock_before = fs::read(&lock_path).unwrap();
        let releases_url = "https://api.github.com/repos/acme/widget/releases?per_page=100";
        let asset_url = "https://api.github.com/repos/acme/widget/releases/assets/77";
        let github_http = FixtureGithubHttp::default()
            .json(
                releases_url,
                r#"[{"tag_name":"0.1.0","assets":[{"name":"provider.wasm","id":77}]}]"#,
            )
            .bytes(asset_url, changed_bytes);
        let github = GithubApi::new(&github_http, None);

        let error = resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[versioned_config(source, "^0.1")]),
            LockMode::Upgrade,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .expect_err("a changed asset id at the same version must retain the checksum pin");

        assert!(
            error.contains("does not match the sha256 pinned"),
            "{error}"
        );
        assert_eq!(fs::read(&lock_path).unwrap(), lock_before);
        assert_eq!(
            github_http
                .requests()
                .iter()
                .map(|request| request.url())
                .collect::<Vec<_>>(),
            [releases_url, asset_url]
        );
    }

    #[test]
    fn github_version_global_cache_mismatch_preserves_project_and_lock() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let expected_bytes = b"locked provider bytes";
        let cached_bytes = b"tampered global provider bytes";
        let expected_sha256 = sha256_bytes(expected_bytes);
        let actual_sha256 = sha256_bytes(cached_bytes);
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: expected_sha256.clone(),
            registry: None,
        });
        let lock_path = provider_lock_path(project.path());
        lock.save(&lock_path).unwrap();
        let lock_before = fs::read(&lock_path).unwrap();
        let global_wasm = global_cache_path_wasm(&user_dirs, &source_key(source), version).unwrap();
        fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        fs::write(global_wasm.as_path(), cached_bytes).unwrap();
        record_test_github_origin_download(&user_dirs, &source_key(source), &expected_sha256, None)
            .unwrap();
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );

        let error = resolve_all_with_http(
            &user_dirs,
            project.path(),
            &loading_configs(&[provider_config(source, None)]),
            LockMode::Normal,
            &FakeRegistryHttp::default(),
        )
        .expect_err("a global cache entry must match the existing lock pin");

        assert!(
            error.contains("SHA256 mismatch for provider 'awscc'"),
            "{error}"
        );
        assert!(error.contains(&expected_sha256), "{error}");
        assert!(error.contains(&actual_sha256), "{error}");
        assert!(
            !project_wasm.exists(),
            "mismatched bytes must not be published"
        );
        assert!(
            !global_wasm.as_path().exists(),
            "a mismatched global cache entry must be removed so the next init can download"
        );
        assert_eq!(fs::read(&lock_path).unwrap(), lock_before);

        let release_url = github_release_by_tag_url(source, "v0.1.0");
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"v0.1.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(&asset_url, expected_bytes);
        let github = GithubApi::new(&github_http, None);
        let rerun = resolve_all_with_github(
            &user_dirs,
            project.path(),
            &loading_configs(&[provider_config(source, None)]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .expect("a rerun must download the lock-matching origin artifact");

        assert_eq!(
            rerun.get("awscc").unwrap().as_path(),
            project_wasm.as_path()
        );
        assert_eq!(fs::read(&project_wasm).unwrap(), expected_bytes);
        assert_eq!(fs::read(global_wasm.as_path()).unwrap(), expected_bytes);
        assert_eq!(fs::read(&lock_path).unwrap(), lock_before);
        assert_eq!(github_http.requested_urls(), [release_url, asset_url]);
    }

    const FRESH_HOME_LOCKED_RELEASE_BYTES: &[u8] = b"lock-matching release provider";

    fn assert_fresh_home_release_lock_pin(mode: LockMode, origin_bytes: &[u8]) {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let locked_sha256 = sha256_bytes(FRESH_HOME_LOCKED_RELEASE_BYTES);
        assert!(fs::read_dir(user_root.path()).unwrap().next().is_none());
        assert!(!user_trust_record_exists(
            &user_dirs,
            &locked_sha256,
            &source_key(source),
        ));

        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: Some(version.into()),
            },
            sha256: locked_sha256.clone(),
            registry: None,
        });
        let lock_path = provider_lock_path(project.path());
        lock.save(&lock_path).unwrap();
        let lock_before = fs::read(&lock_path).unwrap();
        let wasm_path = cache_path_wasm(
            &ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        assert!(!wasm_path.exists());
        assert!(!user_dirs.plugin_cache_dir().exists());
        let release_url = github_release_by_tag_url(source, "v0.1.0");
        let asset_url = github_asset_url(source, 42);
        let http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"v0.1.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(&asset_url, origin_bytes);
        let github = GithubApi::new(&http, None);
        let mut config = provider_config(source, None);
        config.version = Some(VersionConstraint::parse(version).unwrap());
        let result = resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[config]),
            mode,
            &FixtureRegistryHttp::default(),
            &github,
        );

        if mode == LockMode::Locked {
            assert_eq!(fs::read(&lock_path).unwrap(), lock_before);
        }
        assert_eq!(http.requested_urls(), [release_url, asset_url]);
        if origin_bytes != FRESH_HOME_LOCKED_RELEASE_BYTES {
            assert!(!user_dirs.trust_record_dir().exists());
            assert!(!user_trust_record_exists(
                &user_dirs,
                &locked_sha256,
                &source_key(source),
            ));
            assert!(!user_trust_record_exists(
                &user_dirs,
                &sha256_bytes(origin_bytes),
                &source_key(source),
            ));
            assert!(!wasm_path.exists());
            let error = result.expect_err("release bytes must match the committed lock checksum");
            assert!(
                error.contains("sha256")
                    && error.contains(&locked_sha256)
                    && error.contains(&sha256_bytes(origin_bytes)),
                "expected an origin checksum rejection, got: {error}"
            );
        } else {
            let resolved = result.unwrap_or_else(|error| {
                panic!("a matching release lock must work on a fresh HOME: {error}")
            });
            let installed = resolved.get("awscc").unwrap();
            assert_eq!(installed.as_path(), wasm_path.as_path());
            assert_eq!(fs::read(installed.as_path()).unwrap(), origin_bytes);
            assert!(user_trust_record_exists(
                &user_dirs,
                &locked_sha256,
                &source_key(source),
            ));
        }
    }

    #[test]
    fn fresh_home_lock_pin_release_normal_verifies_origin() {
        assert_fresh_home_release_lock_pin(LockMode::Normal, FRESH_HOME_LOCKED_RELEASE_BYTES);
    }

    #[test]
    fn fresh_home_lock_pin_release_locked_verifies_origin() {
        assert_fresh_home_release_lock_pin(LockMode::Locked, FRESH_HOME_LOCKED_RELEASE_BYTES);
    }

    #[test]
    fn fresh_home_lock_pin_release_locked_rejects_mismatching_origin() {
        assert_fresh_home_release_lock_pin(LockMode::Locked, b"changed release provider");
    }

    #[test]
    fn github_origin_install_without_signature_requires_explicit_consent() {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = "github.com/carina-rs/carina-provider-aws";
        let version = "0.1.0";
        let origin_bytes = &remote_egress_component(&["api.example.com"], "origin-without-pin");
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, origin_bytes);
        let github = GithubApi::new(&github_http, None);
        let mut lock = LockFile::default();

        resolve_github_provider_with_client_in(
            &user_dirs,
            project.path(),
            source,
            version,
            "aws",
            &mut lock,
            &github,
        )
        .unwrap();
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, None);
        config.name = "aws".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        let prompt =
            assert_explicit_consent_for_load(&installed, &user_dirs, project.path(), &mut lock);
        assert_eq!(
            prompt,
            "Allow these egress hosts for provider source github.com/carina-rs/carina-provider-aws? [y/N] "
        );

        assert_eq!(github_http.requests()[0].url(), asset_url);
        assert!(
            snapshot_tree(user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some()),
            "origin verification must persist a user-owned trust record"
        );
    }

    #[test]
    fn third_party_github_init_records_origin_trust_and_reuses_cache() {
        let project = tempfile::tempdir().unwrap();
        let user_home = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_home.path());
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/carina-test-only/provider";
        let version = "1.2.3";
        let origin_bytes = b"third-party provider";
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, origin_bytes);
        let github = GithubApi::new(&github_http, None);
        let mut lock = LockFile::default();

        for _ in 0..2 {
            resolve_github_provider_with_client_in(
                &user_dirs,
                project.path(),
                source,
                version,
                "test",
                &mut lock,
                &github,
            )
            .expect("third-party GitHub init must store its origin proof");
        }

        assert_eq!(github_http.requests().len(), 1);
        assert!(
            snapshot_tree(user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some()),
            "every remote source uses the same origin-proof records",
        );
    }

    #[test]
    fn lock_matching_project_artifact_without_user_trust_is_redownloaded() {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = "github.com/carina-rs/carina-provider-aws";
        let version = "0.1.0";
        let origin_bytes = b"lock-matching origin provider";
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(project_wasm.parent().unwrap()).unwrap();
        fs::write(&project_wasm, origin_bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(origin_bytes),
            registry: None,
        });
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, origin_bytes);
        let github = GithubApi::new(&github_http, None);

        resolve_github_provider_with_client_in(
            &user_dirs,
            project.path(),
            source,
            version,
            "aws",
            &mut lock,
            &github,
        )
        .unwrap();

        assert_eq!(github_http.requests().len(), 1);
        assert!(
            snapshot_tree(user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some())
        );
        assert_eq!(fs::read(project_wasm).unwrap(), origin_bytes);
    }

    #[test]
    fn origin_mismatch_without_user_trust_preserves_lock_artifacts_caches_and_records() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/carina-rs/carina-provider-aws";
        let version = "0.1.0";
        let locked_bytes = b"repository-installed locked provider";
        let origin_bytes = b"changed origin provider";
        let locked_sha256 = sha256_bytes(locked_bytes);
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(project_wasm.parent().unwrap()).unwrap();
        fs::write(&project_wasm, locked_bytes).unwrap();
        let global_wasm = global_cache_path_wasm(&user_dirs, &source_key(source), version).unwrap();
        fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        fs::write(global_wasm.as_path(), locked_bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: locked_sha256.clone(),
            registry: None,
        });
        let lock_path = provider_lock_path(project.path());
        lock.save(&lock_path).unwrap();
        let lock_before = fs::read(&lock_path).unwrap();
        let project_before = fs::read(&project_wasm).unwrap();
        let global_before = fs::read(global_wasm.as_path()).unwrap();
        let trust_before = snapshot_tree(trust);
        let release_url = github_release_by_tag_url(source, "v0.1.0");
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"v0.1.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(&asset_url, origin_bytes);
        let github = GithubApi::new(&github_http, None);
        let mut config = provider_config(source, None);
        config.name = "aws".into();

        let error = resolve_all_with_github(
            &user_dirs,
            project.path(),
            &loading_configs(&[config]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .expect_err("an origin download that disagrees with the lock must fail");

        assert!(error.contains("Downloaded provider 'aws'"), "{error}");
        assert!(error.contains(&locked_sha256), "{error}");
        assert!(error.contains(&sha256_bytes(origin_bytes)), "{error}");
        assert_eq!(fs::read(&lock_path).unwrap(), lock_before);
        assert_eq!(fs::read(&project_wasm).unwrap(), project_before);
        assert_eq!(fs::read(global_wasm.as_path()).unwrap(), global_before);
        assert_eq!(snapshot_tree(trust), trust_before);
        assert_eq!(github_http.requested_urls(), [release_url, asset_url]);
    }

    #[test]
    fn github_version_project_cache_mismatch_is_removed_and_reruns_from_origin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let locked_bytes = b"locked provider bytes";
        let tampered_bytes = b"tampered project provider bytes";
        let expected_sha256 = sha256_bytes(locked_bytes);
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: expected_sha256.clone(),
            registry: None,
        });
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(project_wasm.parent().unwrap()).unwrap();
        fs::write(&project_wasm, tampered_bytes).unwrap();
        record_test_github_origin_download(&user_dirs, &source_key(source), &expected_sha256, None)
            .unwrap();
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, locked_bytes);
        let github = GithubApi::new(&github_http, None);

        let error = resolve_github_provider_with_client(
            &user_dirs,
            project.path(),
            source,
            version,
            "awscc",
            &mut lock,
            &github,
        )
        .expect_err("a project cache entry must match the existing lock pin");

        assert_eq!(
            error,
            format!(
                "SHA256 mismatch for provider 'awscc' ({source}@{version}). Expected: {expected_sha256}, got: {}. The mismatched cached copy was removed; re-run `carina init {}` to download it again.",
                sha256_bytes(tampered_bytes),
                project.path().display(),
            )
        );
        assert!(
            !project_wasm.exists(),
            "the mismatched project artifact must be removed before returning"
        );
        let entry = lock.find_by_source(source).unwrap();
        assert_eq!(entry.sha256, expected_sha256);
        assert!(matches!(
            &entry.kind,
            LockEntryKind::GithubRelease { source: _,
                version: locked_version,
                tag: _,
                asset_id: _,
                constraint: Some(constraint),
            } if locked_version.to_string() == version && constraint == "^0.1"
        ));

        let resolved = resolve_github_provider_with_client(
            &user_dirs,
            project.path(),
            source,
            version,
            "awscc",
            &mut lock,
            &github,
        )
        .expect("a rerun must download the lock-matching origin artifact");

        assert_eq!(resolved.as_path(), project_wasm.as_path());
        assert_eq!(fs::read(resolved.as_path()).unwrap(), locked_bytes);
        assert_eq!(github_http.requests()[0].url(), asset_url);
    }

    #[test]
    fn github_version_global_cache_match_without_user_trust_is_redownloaded() {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let cached_bytes = b"lock-matching global provider bytes";
        let sha256 = sha256_bytes(cached_bytes);
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256.clone(),
            registry: None,
        });
        let lock_path = provider_lock_path(project.path());
        lock.save(&lock_path).unwrap();
        let lock_before = fs::read(&lock_path).unwrap();
        let global_wasm = global_cache_path_wasm(&user_dirs, &source_key(source), version).unwrap();
        fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        fs::write(global_wasm.as_path(), cached_bytes).unwrap();
        let release_url = github_release_by_tag_url(source, "v0.1.0");
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default()
            .json(
                &release_url,
                r#"{"tag_name":"v0.1.0","assets":[{"name":"provider.wasm","id":42}]}"#,
            )
            .bytes(&asset_url, cached_bytes);
        let github = GithubApi::new(&github_http, None);

        let resolved = resolve_all_with_github_in(
            &user_dirs,
            project.path(),
            &loading_configs(&[provider_config(source, None)]),
            LockMode::Normal,
            &FixtureRegistryHttp::default(),
            &github,
        )
        .unwrap();
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );

        assert_eq!(
            resolved.get("awscc").unwrap().as_path(),
            project_wasm.as_path()
        );
        assert_eq!(fs::read(&project_wasm).unwrap(), cached_bytes);
        assert_eq!(github_http.requested_urls(), [release_url, asset_url]);
        assert!(
            snapshot_tree(user_dirs.trust_record_dir())
                .iter()
                .any(|(_, contents)| contents.is_some())
        );
        assert_eq!(fs::read(&lock_path).unwrap(), lock_before);
        let saved = load_lock_file_for_test(&lock_path).unwrap().unwrap();
        assert_eq!(saved.find_by_source(source).unwrap().sha256, sha256);
    }

    #[test]
    fn github_version_global_cache_without_lock_is_replaced_from_origin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let cached_bytes = b"untrusted global provider bytes";
        let origin_bytes = b"fresh origin provider bytes";
        let global_wasm = global_cache_path_wasm(&user_dirs, &source_key(source), version).unwrap();
        fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        fs::write(global_wasm.as_path(), cached_bytes).unwrap();
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, origin_bytes);
        let github = GithubApi::new(&github_http, None);
        let mut lock = LockFile::default();

        let resolved = resolve_github_provider_with_client(
            &user_dirs,
            project.path(),
            source,
            version,
            "awscc",
            &mut lock,
            &github,
        )
        .unwrap();

        assert_eq!(fs::read(resolved.as_path()).unwrap(), origin_bytes);
        assert_eq!(fs::read(global_wasm.as_path()).unwrap(), origin_bytes);
        assert_eq!(
            lock.find_by_source(source).unwrap().sha256,
            sha256_bytes(origin_bytes)
        );
        assert_eq!(github_http.requests()[0].url(), asset_url);
    }

    #[test]
    fn github_version_project_cache_without_lock_is_replaced_from_origin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let cached_bytes = b"untrusted project-local provider bytes";
        let origin_bytes = b"fresh origin bytes for local replacement";
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(project_wasm.parent().unwrap()).unwrap();
        fs::write(&project_wasm, cached_bytes).unwrap();
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, origin_bytes);
        let github = GithubApi::new(&github_http, None);
        let mut lock = LockFile::default();

        let resolved = resolve_github_provider_with_client_in(
            &user_dirs,
            project.path(),
            source,
            version,
            "awscc",
            &mut lock,
            &github,
        )
        .unwrap();

        assert_eq!(resolved.as_path(), project_wasm.as_path());
        assert_eq!(fs::read(&project_wasm).unwrap(), origin_bytes);
        assert_eq!(
            lock.find_by_source(source).unwrap().sha256,
            sha256_bytes(origin_bytes)
        );
        assert_eq!(github_http.requests()[0].url(), asset_url);
    }

    #[test]
    fn github_version_fresh_download_mismatch_is_not_published_or_repinned() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let locked_bytes = b"locked origin provider bytes";
        let downloaded_bytes = b"unexpected replacement origin bytes";
        let expected_sha256 = sha256_bytes(locked_bytes);
        let actual_sha256 = sha256_bytes(downloaded_bytes);
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: expected_sha256.clone(),
            registry: None,
        });
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, downloaded_bytes);
        let github = GithubApi::new(&github_http, None);
        let project_wasm = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );

        let error = resolve_github_provider_with_client_in(
            &user_dirs,
            project.path(),
            source,
            version,
            "awscc",
            &mut lock,
            &github,
        )
        .expect_err("a fresh download must not replace an existing lock pin");

        assert_eq!(
            error,
            format!(
                "Downloaded provider 'awscc' ({source}@{version}) does not match the sha256 pinned in carina-providers.lock. Expected: {expected_sha256}, got: {actual_sha256}. The origin artifact changed after it was pinned. A published version must not change. Do not use it; check with the provider's publisher. To move on, set `version` to another, newer release and run `carina init --upgrade {}`.",
                project.path().display(),
            )
        );
        assert!(
            !project_wasm.exists(),
            "mismatched bytes must not be published"
        );
        assert_eq!(lock.find_by_source(source).unwrap().sha256, expected_sha256);
    }

    #[test]
    fn github_version_fresh_download_match_preserves_existing_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let downloaded_bytes = b"lock-matching origin provider bytes";
        let expected_sha256 = sha256_bytes(downloaded_bytes);
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: Some("^0.1".into()),
            },
            sha256: expected_sha256.clone(),
            registry: None,
        });
        let asset_url = github_asset_url(source, 42);
        let github_http = FixtureGithubHttp::default().bytes(&asset_url, downloaded_bytes);
        let github = GithubApi::new(&github_http, None);

        let resolved = resolve_github_provider_with_client_in(
            &user_dirs,
            project.path(),
            source,
            version,
            "awscc",
            &mut lock,
            &github,
        )
        .unwrap();

        assert_eq!(fs::read(resolved.as_path()).unwrap(), downloaded_bytes);
        let entry = lock.find_by_source(source).unwrap();
        assert_eq!(entry.sha256, expected_sha256);
        assert!(matches!(
            &entry.kind,
            LockEntryKind::GithubRelease { source: _,
                version: locked_version,
                tag: _,
                asset_id: _,
                constraint: Some(constraint),
            } if locked_version.to_string() == version && constraint == "^0.1"
        ));
    }

    #[test]
    fn global_cache_path_wasm_preserves_github_and_registry_layouts() {
        let root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(root.path());

        for (source, relative) in [
            (
                "github.com/carina-rs/carina-provider-awscc",
                "github.com/carina-rs/carina-provider-awscc/0.1.0/carina-provider-awscc.wasm",
            ),
            ("carina-rs/awscc", "carina-rs/awscc/0.1.0/awscc.wasm"),
            (
                "registry.example.com/carina-rs/awscc",
                "registry.example.com/carina-rs/awscc/0.1.0/awscc.wasm",
            ),
        ] {
            assert_eq!(
                global_cache_path_wasm(&user_dirs, &source_key(source), "0.1.0")
                    .unwrap()
                    .as_path(),
                user_dirs.plugin_cache_dir().join(relative)
            );
        }
    }

    /// Issue #2018: a lock file + global-cache hit must not mask a missing
    /// local `.carina/`. The project-local directory is the source of truth.
    #[test]
    fn find_installed_provider_revision_requires_local_install_not_global_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();

        let user_dirs = UserDirs::under(&tmp.path().join("user"));

        let source = "github.com/carina-rs/carina-provider-awscc";
        let sha = commit_sha(TEST_COMMIT_SHA);

        let lock_path = base.join("carina-providers.lock");
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(source, "main", sha.as_str()));
        lock.save(&lock_path).unwrap();

        let global_wasm = crate::revision_resolver::global_cache_path_revision(
            &user_dirs,
            &github_source(source),
            &sha,
        )
        .unwrap();
        fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        fs::File::create(global_wasm.as_path())
            .unwrap()
            .write_all(b"fake wasm from a prior project")
            .unwrap();

        let config = provider_config(source, Some("main"));
        let err = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &config.loading_projection(),
        )
        .expect_err("missing local .carina/ must not be masked by a global-cache hit");
        assert!(err.to_string().contains("carina init"), "got: {err}");
    }

    #[test]
    fn find_installed_provider_version_requires_local_install_not_global_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();

        let user_dirs = UserDirs::under(&tmp.path().join("user"));

        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";

        let lock_path = base.join("carina-providers.lock");
        let mut lock = LockFile::default();
        lock.upsert(github_release_entry(source, version));
        lock.save(&lock_path).unwrap();

        let global_wasm = global_cache_path_wasm(&user_dirs, &source_key(source), version).unwrap();
        fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        fs::File::create(global_wasm.as_path())
            .unwrap()
            .write_all(b"fake wasm from a prior project")
            .unwrap();

        let config = provider_config(source, None);
        let err = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &config.loading_projection(),
        )
        .expect_err("missing local .carina/ must not be masked by a global-cache hit");
        assert!(err.to_string().contains("carina init"), "got: {err}");
    }

    #[test]
    fn find_installed_provider_rejects_artifact_that_mismatches_lock_sha256() {
        let project = tempfile::tempdir().unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let artifact_bytes = b"tampered installed provider";
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, artifact_bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(b"locked installed provider"),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();

        let fingerprint = provider_artifact_fingerprint(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &provider_config(source, None).loading_projection(),
        );
        assert!(
            fingerprint.artifact.is_some(),
            "the drift probe must observe artifact metadata without hashing provider bytes"
        );
        assert!(
            fingerprint.lock_file.is_some(),
            "the drift probe must observe lock-file metadata"
        );
        let error = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &provider_config(source, None).loading_projection(),
        )
        .expect_err("the runtime loader must verify lock-controlled provider bytes");

        assert!(
            error.to_string().contains(&format!(
                "installed artifact {source}@{version} does not match carina-providers.lock"
            )),
            "{error}"
        );
        assert!(
            error.to_string().contains(&sha256_bytes(artifact_bytes)),
            "{error}"
        );
        assert!(error.to_string().contains("carina init"), "{error}");
    }

    #[test]
    fn provider_artifact_fingerprint_checks_direct_file_path_and_wasm_extension() {
        let project = tempfile::tempdir().unwrap();
        let wasm = project.path().join("local.wasm");
        let native = project.path().join("local-provider");
        fs::write(&wasm, b"local wasm").unwrap();
        fs::write(&native, b"native binary").unwrap();

        assert!(
            provider_artifact_fingerprint(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                &provider_config(&format!("file://{}", wasm.display()), None).loading_projection()
            )
            .artifact
            .is_some()
        );
        assert!(
            provider_artifact_fingerprint(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                &provider_config(&format!("file://{}", native.display()), None)
                    .loading_projection()
            )
            .artifact
            .is_none()
        );
        fs::remove_file(&wasm).unwrap();
        assert!(
            provider_artifact_fingerprint(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                &provider_config(&format!("file://{}", wasm.display()), None).loading_projection()
            )
            .artifact
            .is_none()
        );
    }

    #[test]
    fn cached_provider_load_errors_preserve_project_spelling() {
        let cwd = std::env::current_dir().unwrap();
        let temp = tempfile::tempdir_in(&cwd).unwrap();
        let directory = temp.path().join("infra");
        fs::create_dir(&directory).unwrap();
        let relative = Path::new(temp.path().file_name().unwrap()).join("infra");
        let source = "github.com/example/provider-widget";
        let version = "1.0.0";
        let sha = commit_sha("abc123def456789012345678901234567890abcd");
        let bytes = b"malformed wasm component";
        let source_path = temp.path().join("local.wasm");
        fs::write(&source_path, bytes).unwrap();

        for spelling in [
            relative.clone(),
            Path::new(".").join(&relative),
            relative.join("..").join("infra"),
            directory.clone(),
        ] {
            let project = ResolvedPath::new(&spelling).unwrap();
            for cache_kind in ["version", "revision", "file"] {
                let (config, artifact, suffix, kind) = match cache_kind {
                    "version" => (
                        provider_config(source, None),
                        cache_path_wasm(&project, &source_key(source), version),
                        ".carina/providers/github.com/example/provider-widget/1.0.0/provider-widget.wasm",
                        LockEntryKind::GithubRelease {
                            source: github_source(source),
                            version: Version::parse(version).unwrap(),
                            tag: ReleaseTag::from_lock(format!("v{version}")),
                            asset_id: release_asset_id(42),
                            constraint: None,
                        },
                    ),
                    "revision" => (
                        provider_config(source, Some("main")),
                        crate::revision_resolver::cache_path_revision(
                            &project,
                            &github_source(source),
                            &sha,
                        ),
                        ".carina/providers/github.com/example/provider-widget/rev-abc123def456/provider-widget.wasm",
                        LockEntryKind::Revision {
                            source: github_source(source),
                            revision: "main".into(),
                            resolved_sha: sha.clone(),
                            artifact_id: ArtifactId::from_lock(42),
                        },
                    ),
                    "file" => {
                        let config =
                            provider_config(&format!("file://{}", source_path.display()), None);
                        let artifact = file_provider_cache_path(
                            &project,
                            &WasmArtifactPath::new(source_path.clone(), "awscc").unwrap(),
                            "awscc",
                        )
                        .unwrap();
                        (
                            config,
                            artifact,
                            ".carina/providers/file/local/local.wasm",
                            LockEntryKind::File {
                                source: test_file_source(&format!(
                                    "file://{}",
                                    source_path.display()
                                )),
                            },
                        )
                    }
                    _ => unreachable!(),
                };
                fs::create_dir_all(artifact.as_path().parent().unwrap()).unwrap();
                fs::write(artifact.as_path(), bytes).unwrap();
                let mut lock = LockFile::default();
                lock.upsert(LockEntry {
                    name: config.name.clone(),
                    kind,
                    sha256: sha256_bytes(bytes),
                    registry: None,
                });
                lock.save(&provider_lock_path(&directory)).unwrap();

                let installed =
                    find_installed_provider(&project, &config.loading_projection()).unwrap();
                assert_eq!(installed.artifact_bytes().as_bytes(), bytes);
                assert_eq!(installed.path().as_path(), artifact.as_path());
                assert_eq!(
                    artifact.io_locator(),
                    &project.persisted_path().join(suffix).unwrap()
                );
                assert_eq!(
                    artifact.display().to_string(),
                    spelling.join(suffix).display().to_string()
                );
                assert_eq!(artifact.resolve(&project).unwrap().read().unwrap(), bytes);
                let error = installed.with_load_error(io::Error::other("malformed wasm component"));
                assert_eq!(
                    error.loader_error().unwrap().to_string(),
                    "malformed wasm component"
                );
                assert_eq!(
                    error
                        .to_string()
                        .lines()
                        .find(|line| line.starts_with("Artifact: ")),
                    Some(format!("Artifact: {}", spelling.join(suffix).display()).as_str()),
                    "{cache_kind} cache must retain the user's project spelling"
                );
            }
        }
    }

    #[test]
    fn installed_provider_and_fingerprint_accept_a_relative_project_locator() {
        let cwd = std::env::current_dir().unwrap();
        let temp = tempfile::tempdir_in(&cwd).unwrap();
        let directory = temp.path().join("infra");
        fs::create_dir(&directory).unwrap();
        let relative = Path::new(temp.path().file_name().unwrap()).join("infra");
        let project = ResolvedPath::new(&relative).unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let bytes = b"verified installed provider";
        let artifact = cache_path_wasm(&project, &source_key(source), version);
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(&directory)).unwrap();
        let config = provider_config(source, None);

        let installed = find_installed_provider(&project, &config.loading_projection())
            .expect("a complete cache locator must not be joined to infra again");
        assert_eq!(installed.path().as_path(), artifact.as_path());
        let fingerprint = provider_artifact_fingerprint(&project, &config.loading_projection());
        assert!(
            fingerprint.artifact.is_some(),
            "drift polling must inspect the same artifact"
        );
        assert!(fingerprint.lock_file.is_some());
    }

    #[test]
    fn find_installed_provider_accepts_artifact_that_matches_lock_sha256() {
        let project = tempfile::tempdir().unwrap();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";
        let artifact_bytes = b"verified installed provider";
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, artifact_bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(artifact_bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();

        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &provider_config(source, None).loading_projection(),
        )
        .expect("the lock-matching provider should be loadable");

        assert_eq!(installed.path().as_path(), wasm_path.as_path());
        assert_eq!(
            installed.provenance(),
            ProviderArtifactProvenance::LockFile {
                project_dir: project.path().to_path_buf(),
                pin: LockedProviderPin::GithubRelease {
                    version: version.into(),
                    tag: ReleaseTag::from_lock(format!("v{version}")),
                    asset_id: release_asset_id(42),
                    constraint: None,
                },
            }
        );
    }

    #[tokio::test]
    async fn lock_file_load_keeps_verified_bytes_and_reports_the_remote_source() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source = "github.com/example/carina-provider-awscc";
        let version = "0.1.0";
        let original_bytes = b"verified installed provider";
        let swapped_bytes = b"provider swapped after verification";
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, original_bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(original_bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();

        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &provider_config(source, None).loading_projection(),
        )
        .expect("the lock-matching provider should be loadable");
        fs::write(&wasm_path, swapped_bytes).unwrap();

        let (loaded, load_source) = installed
            .load_with(&user_dirs, |verified| async move {
                Ok::<_, std::convert::Infallible>((
                    verified.bytes().as_bytes().to_vec(),
                    verified.identity().source().clone(),
                ))
            })
            .await
            .unwrap();

        assert_eq!(loaded, original_bytes);
        assert_ne!(loaded, swapped_bytes);
        assert_eq!(
            load_source,
            ProviderLoadSource::Remote {
                source: source_key(source),
            }
        );
    }

    #[tokio::test]
    async fn load_with_keeps_file_source_bytes_after_source_is_replaced() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source_path = project.path().join("local-provider.wasm");
        let original_bytes = b"local provider at lookup";
        let swapped_bytes = b"local provider swapped after lookup";
        fs::write(&source_path, original_bytes).unwrap();
        let config = provider_config(&format!("file://{}", source_path.display()), None);

        let installed = find_file_provider_source(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .expect("the file provider should be loadable at lookup");
        fs::write(&source_path, swapped_bytes).unwrap();

        let loaded = installed
            .load_with(&user_dirs, |verified| async move {
                Ok::<_, std::convert::Infallible>(verified.bytes().as_bytes().to_vec())
            })
            .await
            .unwrap();

        assert_eq!(loaded, original_bytes);
        assert_ne!(loaded, swapped_bytes);
    }

    #[tokio::test]
    async fn installed_file_provider_keeps_installed_bytes_after_source_rebuild() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source_path = project.path().join("local-provider.wasm");
        let original_bytes = b"local provider installed by init";
        let rebuilt_bytes = b"local provider rebuilt after init";
        fs::write(&source_path, original_bytes).unwrap();
        let config = provider_config(&format!("file://{}", source_path.display()), None);
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(std::slice::from_ref(&config)),
            LockMode::Normal,
        )
        .unwrap();

        let rebuilt_path = project.path().join("rebuilt-local-provider.wasm");
        fs::write(&rebuilt_path, rebuilt_bytes).unwrap();
        fs::rename(&rebuilt_path, &source_path).unwrap();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        let loaded = installed
            .load_with(&user_dirs, |verified| async move {
                Ok::<_, std::convert::Infallible>(verified.bytes().as_bytes().to_vec())
            })
            .await
            .unwrap();

        assert_ne!(installed.path().as_path(), source_path);
        assert_eq!(loaded, original_bytes);
        assert_ne!(loaded, rebuilt_bytes);
    }

    #[tokio::test]
    async fn file_load_identity_hashes_the_retained_bytes() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source_path = project.path().join("local-provider.wasm");
        let retained_bytes = b"local provider retained at lookup";
        fs::write(&source_path, retained_bytes).unwrap();
        let config = provider_config(&format!("file://{}", source_path.display()), None);
        let installed = find_file_provider_source(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        fs::write(&source_path, b"different bytes after lookup").unwrap();

        let artifact = installed
            .load_with(&user_dirs, |verified| async move {
                Ok::<_, std::convert::Infallible>(verified.artifact().clone())
            })
            .await
            .unwrap();

        assert_eq!(
            artifact.sha256(),
            format!("{:x}", Sha256::digest(retained_bytes))
        );
        assert_eq!(artifact.origin(), &LoadedArtifactOrigin::File);
    }

    #[cfg(unix)]
    #[test]
    fn init_egress_read_keeps_waiting_install_directory_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        for remote in [false, true] {
            for populated_replacement in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let project = temp.path().join("project");
                let original = temp.path().join("original");
                let replacement = temp.path().join("replacement");
                for directory in [&project, &original, &replacement] {
                    fs::create_dir(directory).unwrap();
                }
                let alias = project.join(".carina");
                std::os::unix::fs::symlink(&original, &alias).unwrap();
                let root = ResolvedPath::new(&project).unwrap();
                let first = ProviderInstallLock::acquire(&root).unwrap();
                let changed_alias = alias.clone();
                let changed_target = replacement.clone();
                ProviderInstallLock::on_blocking_acquire_for_test(move || {
                    fs::remove_file(&changed_alias).unwrap();
                    std::os::unix::fs::symlink(&changed_target, &changed_alias).unwrap();
                    drop(first);
                });
                let guard = ProviderInstallLock::acquire(&root).unwrap();
                // This lock protects the replacement throughout the old pin's read.
                let other_guard = ProviderInstallLock::acquire(&root).unwrap();
                let bytes = b"provider installed through original directory pin";
                let source_file = project.join("source.wasm");
                fs::write(&source_file, bytes).unwrap();
                let config = if remote {
                    provider_config("github.com/carina-rs/carina-provider-awscc", None)
                } else {
                    provider_config(&format!("file://{}", source_file.display()), None)
                };
                let source = config.source.as_ref().unwrap();
                let mut lock = LockFile::default();
                let artifact = if let ProviderSource::Remote(remote_source) = source {
                    let version = "0.1.0";
                    lock.upsert(LockEntry {
                        name: config.name.clone(),
                        kind: LockEntryKind::GithubRelease {
                            source: github_source(remote_source.source_key().as_str()),
                            version: Version::parse(version).unwrap(),
                            tag: ReleaseTag::from_lock(format!("v{version}")),
                            asset_id: release_asset_id(42),
                            constraint: None,
                        },
                        sha256: sha256_bytes(bytes),
                        registry: None,
                    });
                    cache_path_wasm(&root, &remote_source.source_key(), version)
                } else {
                    let source = WasmArtifactPath::new(source_file.clone(), &config.name).unwrap();
                    file_provider_cache_path(&root, &source, &config.name).unwrap()
                };
                install_project_artifact_atomically(
                    &guard,
                    &root.join("source.wasm").unwrap(),
                    &artifact,
                )
                .unwrap();
                if populated_replacement {
                    let replacement_artifact = other_guard.project_artifact(&artifact).unwrap();
                    replacement_artifact
                        .parent()
                        .unwrap()
                        .create_dir_all()
                        .unwrap();
                    replacement_artifact
                        .atomic_replace(b"unprotected replacement provider")
                        .unwrap();
                }

                let resolved = match source {
                    ProviderSource::Remote(remote_source) => {
                        let source_key = remote_source.source_key();
                        let entry = lock.find_by_source_key(&source_key).unwrap();
                        record_test_github_origin_download(
                            &user_dirs,
                            &source_key,
                            &entry.sha256,
                            None,
                        )
                        .unwrap();
                        let permit =
                            CacheReusePermit::check(&user_dirs, &entry.sha256, &source_key)
                                .unwrap();
                        let verified =
                            VerifiedArtifact::from_cache(&permit, entry, &config.name, &guard)
                                .unwrap();
                        guard
                            .project_artifact(&artifact)
                            .unwrap()
                            .atomic_replace(b"changed after resolution")
                            .unwrap();
                        ResolvedProviderArtifact::Remote(Box::new(verified))
                    }
                    ProviderSource::File(file_source) => ResolvedProviderArtifact::File {
                        path: artifact.clone(),
                        source: file_source.clone(),
                    },
                };
                let installed = installed_provider_from_resolved(
                    &guard,
                    &config.loading_projection(),
                    resolved,
                )
                .unwrap();

                assert_eq!(
                    installed.artifact_bytes().as_bytes(),
                    bytes,
                    "init must inspect the artifact protected by its install guard"
                );
                assert_eq!(installed.path(), &artifact);
            }
        }
    }

    // macOS APFS rejects non-UTF-8 names.
    #[cfg(target_os = "linux")]
    #[test]
    fn file_provider_install_preserves_non_utf8_project_directory() {
        use std::os::unix::ffi::OsStringExt;

        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp
            .path()
            .join(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
        fs::create_dir(&project_dir).unwrap();
        let bytes = wasm_encoder::Component::new().finish();
        fs::write(temp.path().join("local.wasm"), &bytes).unwrap();
        let project = ResolvedPath::new(&project_dir).unwrap();
        let guard = ProviderInstallLock::acquire(&project).unwrap();
        let mut lock = LockFile::default();
        let source_path = temp.path().join("local.wasm");
        let file_path = source_path.to_str().unwrap();

        let installed = resolve_file_provider(
            &guard,
            "local",
            &test_file_source(&format!("file://{file_path}")),
            &mut lock,
        )
        .expect("init must install inside a project with non-UTF-8 path bytes");

        assert_eq!(
            installed.as_path(),
            project_dir.join(".carina/providers/file/local/local.wasm")
        );
        assert_eq!(
            guard.project_artifact(&installed).unwrap().read().unwrap(),
            bytes
        );
        assert_eq!(fs::read(installed.as_path()).unwrap(), bytes);
        assert_eq!(lock.provider.len(), 1);
        assert_eq!(lock.provider[0].name, "local");
        assert_eq!(lock.provider[0].sha256, sha256_bytes(&bytes));
    }

    // macOS APFS rejects non-UTF-8 names.
    #[cfg(target_os = "linux")]
    #[test]
    fn remote_provider_cache_preserves_non_utf8_project_directory() {
        use std::os::unix::ffi::OsStringExt;

        let temp = tempfile::tempdir().unwrap();
        let project_dir = temp
            .path()
            .join(std::ffi::OsString::from_vec(b"project-\xff".to_vec()));
        fs::create_dir(&project_dir).unwrap();
        let project = ResolvedPath::new(&project_dir).unwrap();
        let source = source_key("github.com/example/provider-widget");

        let cache = cache_path_wasm(&project, &source, "1.0.0");

        assert_eq!(
            cache.as_path(),
            project_dir.join(
                ".carina/providers/github.com/example/provider-widget/1.0.0/provider-widget.wasm"
            )
        );
        let revision = crate::revision_resolver::cache_path_revision(
            &project,
            &github_source("github.com/example/provider-widget"),
            &commit_sha("abc123def456789012345678901234567890abcd"),
        );
        assert_eq!(
            revision.as_path(),
            project_dir.join(".carina/providers/github.com/example/provider-widget/rev-abc123def456/provider-widget.wasm")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_provider_lookup_and_egress_ignore_symlink_retarget() {
        let user_dirs = carina_core::TestUserDirs::new();
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let replacement = temp.path().join("replacement");
        let alias = temp.path().join("alias");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&replacement).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let source = alias.join("provider.wasm");
        fs::write(&source, b"original provider").unwrap();
        let config = provider_config(&format!("file://{}", source.display()), None);
        let wasm = WasmArtifactPath::new(source.clone(), &config.name).unwrap();
        let cached = file_provider_cache_path(
            &carina_core::paths::ResolvedPath::new(&alias).unwrap(),
            &wasm,
            &config.name,
        )
        .unwrap();
        fs::create_dir_all(cached.as_path().parent().unwrap()).unwrap();
        fs::write(cached.as_path(), b"original provider").unwrap();

        let pinned = ResolvedPath::new(&alias).unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&replacement, &alias).unwrap();
        fs::write(
            alias.join("carina-providers.lock"),
            b"invalid replacement lock",
        )
        .unwrap();
        fs::write(&source, b"replacement provider").unwrap();

        assert!(LockFile::load(&pinned).unwrap().is_none());
        validate_lock_constraints(&pinned, &loading_configs(std::slice::from_ref(&config)))
            .unwrap();
        let installed = find_installed_provider(&pinned, &config.loading_projection()).unwrap();
        let load = installed
            .load_with(&user_dirs, |verified| async {
                Ok::<_, std::convert::Infallible>(verified)
            })
            .await
            .unwrap();
        assert_eq!(load.bytes().as_bytes(), b"original provider");
        assert!(!load.identity().trust().is_carina_rs_signed());
        assert!(load_locked_egress(&pinned, &load).unwrap().is_none());
        assert!(installed.path().as_path().starts_with(&alias));
    }

    #[tokio::test]
    async fn load_with_binds_identity_to_retained_artifact_bytes() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source_path = project.path().join("local-provider.wasm");
        let artifact_bytes = b"resolver-owned local provider";
        fs::write(&source_path, artifact_bytes).unwrap();
        let config = provider_config(&format!("file://{}", source_path.display()), None);
        let installed = find_file_provider_source(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();

        let (loaded_bytes, configured_name, trust_class) = installed
            .load_with(&user_dirs, |verified| async move {
                Ok::<_, std::convert::Infallible>((
                    verified.bytes().as_bytes().to_vec(),
                    verified.identity().configured_name().to_string(),
                    verified.identity().trust().is_carina_rs_signed(),
                ))
            })
            .await
            .unwrap();

        assert_eq!(loaded_bytes, artifact_bytes);
        assert_eq!(configured_name, "awscc");
        assert!(!trust_class);
    }

    #[tokio::test]
    async fn file_provider_without_grant_is_untrusted_and_preserves_local_source_path() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source_path = project.path().join("local-provider.wasm");
        fs::write(&source_path, b"local provider").unwrap();
        let expected_source_path = carina_core::paths::PersistedPath::new(&source_path).unwrap();
        let config = provider_config(&format!("file://{}", source_path.display()), None);
        let installed = find_file_provider_source(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();

        let (class, source) = installed
            .load_with(&user_dirs, |verified| async move {
                Ok::<_, std::convert::Infallible>((
                    verified.identity().trust().is_carina_rs_signed(),
                    verified.identity().source().clone(),
                ))
            })
            .await
            .unwrap();

        assert!(!class);
        assert!(matches!(
            source,
            crate::ProviderLoadSource::LocalFile { path, source, .. }
                if path == expected_source_path
                    && source == carina_core::paths::DisplayPath::new("local-provider.wasm").unwrap()
        ));
    }

    #[test]
    fn missing_remote_user_trust_record_requires_explicit_consent() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/carina-rs/carina-provider-aws";
        let version = "0.1.0";
        let bytes = &remote_egress_component(&["api.example.com"], "consent-required");
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, None);
        config.name = "aws".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        let prompt =
            assert_explicit_consent_for_load(&installed, &user_dirs, project.path(), &mut lock);
        assert_eq!(
            prompt,
            "Allow these egress hosts for provider source github.com/carina-rs/carina-provider-aws? [y/N] "
        );
    }

    #[test]
    fn broken_remote_user_trust_record_is_a_load_error() {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = "github.com/carina-rs/carina-provider-aws";
        let version = "0.1.0";
        let bytes = &remote_egress_component(&["api.example.com"], "consent-required");
        let sha256 = sha256_bytes(bytes);
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, bytes).unwrap();
        record_test_github_origin_download(&user_dirs, &source_key(source), &sha256, None).unwrap();
        let record_path = snapshot_tree(user_dirs.trust_record_dir())
            .into_iter()
            .find_map(|(path, contents)| contents.map(|_| user_dirs.trust_record_dir().join(path)))
            .unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256,
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, None);
        config.name = "aws".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        let mut wrong_digest = record.clone();
        wrong_digest["sha256"] = "00".repeat(32).into();
        let mut wrong_source = record.clone();
        wrong_source["source"] = "github.com/example/provider-widget".into();
        let mut invalid_timestamp = record;
        invalid_timestamp["recorded_at"] = "not a timestamp".into();
        for (contents, problem) in [
            (
                b"{broken json".to_vec(),
                "Failed to parse provider trust record",
            ),
            (
                serde_json::to_vec(&wrong_digest).unwrap(),
                "does not match its requested source and sha256",
            ),
            (
                serde_json::to_vec(&wrong_source).unwrap(),
                "does not match its requested source and sha256",
            ),
            (
                serde_json::to_vec(&invalid_timestamp).unwrap(),
                "has an invalid recorded_at timestamp",
            ),
        ] {
            fs::write(&record_path, contents).unwrap();
            assert!(
                CacheReusePermit::check(&user_dirs, &lock.provider[0].sha256, &source_key(source))
                    .is_none()
            );
            assert_unusable_remote_user_trust_load(
                &installed,
                &user_dirs,
                project.path(),
                source,
                problem,
            );
        }
    }

    #[test]
    fn unusable_remote_user_trust_record_dir_is_a_load_error() {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        fs::create_dir_all(user_dirs.trust_record_dir().parent().unwrap()).unwrap();
        fs::write(user_dirs.trust_record_dir(), b"not a directory").unwrap();
        let source = "github.com/carina-rs/carina-provider-aws";
        let version = "0.1.0";
        let bytes = &remote_egress_component(&["api.example.com"], "consent-required");
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, None);
        config.name = "aws".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        assert_unusable_remote_user_trust_load(
            &installed,
            &user_dirs,
            project.path(),
            source,
            "Failed to read provider trust record",
        );
    }

    fn assert_unusable_remote_user_trust_load(
        installed: &InstalledProvider,
        user_dirs: &UserDirs,
        project: &Path,
        source: &str,
        problem: &str,
    ) {
        let loader_called = std::cell::Cell::new(false);
        let error = block_on(installed.load_with(user_dirs, |_| {
            loader_called.set(true);
            async { Ok::<_, io::Error>(()) }
        }))
        .expect_err("an unusable verification record must stop provider loading");
        assert!(!loader_called.get());
        assert!(
            std::error::Error::source(&error).is_none(),
            "the self-contained Display contract must not expose the rendered child again"
        );
        let record_error = match &error.error {
            ProviderArtifactLoadFailure::UserTrust(record) => &record.problem,
            ProviderArtifactLoadFailure::Loader(_) => panic!("expected a typed trust-record error"),
        };
        assert!(
            record_error.display_chain().contains(problem),
            "{record_error}"
        );
        if problem == "Failed to parse provider trust record" {
            assert!(
                std::error::Error::source(record_error)
                    .unwrap()
                    .is::<serde_json::Error>()
            );
        } else if problem == "Failed to read provider trust record" {
            assert!(
                std::error::Error::source(record_error)
                    .unwrap()
                    .is::<io::Error>()
            );
        }
        assert_eq!(
            error.to_string().lines().next().unwrap(),
            format!(
                "provider source {source} verification record is unusable: {}; run `{}`",
                record_error.display_chain(),
                ProjectCommand::new("init", project)
            )
        );
        assert_eq!(error.to_string().matches(problem).count(), 1);
        let sync_error = installed.verified_load::<io::Error>(user_dirs).unwrap_err();
        assert_eq!(sync_error.to_string(), error.to_string());
        assert!(std::error::Error::source(&sync_error).is_none());
    }

    #[test]
    fn cached_artifact_with_prior_permit_rechecks_unusable_user_trust_record() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source = "example/widget";
        let (_, lock) = installed_registry_consent_fixture(
            project.path(),
            &user_dirs,
            source,
            Some(&current_carina_rs_signature()),
        );
        let entry = &lock.provider[0];
        let permit = CacheReusePermit::check(&user_dirs, &entry.sha256, &source_key(source))
            .expect("a valid record must initially permit reuse");
        let record_path = snapshot_tree(user_dirs.trust_record_dir())
            .into_iter()
            .find_map(|(path, contents)| contents.map(|_| user_dirs.trust_record_dir().join(path)))
            .unwrap();
        fs::write(record_path, b"{broken json").unwrap();
        assert!(CacheReusePermit::check(&user_dirs, &entry.sha256, &source_key(source)).is_none());

        let project_dir = ResolvedPath::new(project.path()).unwrap();
        let install_lock = ProviderInstallLock::acquire(&project_dir).unwrap();
        let artifact =
            VerifiedArtifact::from_cache(&permit, entry, "widget", &install_lock).unwrap();
        let installed = InstalledProvider::from_verified(artifact, "widget".into());
        assert_unusable_remote_user_trust_load(
            &installed,
            &user_dirs,
            project.path(),
            source,
            "Failed to parse provider trust record",
        );
    }

    #[test]
    fn github_revision_without_pin_requires_explicit_consent() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/carina-rs/carina-provider-aws";
        let revision = "main";
        let resolved_sha =
            CommitSha::new("deadbeefcafe1234567890abcdef1234567890ab".into()).unwrap();
        let bytes = &remote_egress_component(&["api.example.com"], "revision-consent");
        let wasm_path = crate::revision_resolver::cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &github_source(source),
            &resolved_sha,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, bytes).unwrap();
        let mut sidecar_path = wasm_path.as_os_str().to_os_string();
        sidecar_path.push(".artifact-id");
        fs::write(PathBuf::from(sidecar_path), b"42\n").unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::Revision {
                source: github_source(source),
                revision: revision.into(),
                resolved_sha,
                artifact_id: ArtifactId::from_lock(42),
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, Some(revision));
        config.name = "aws".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        let prompt =
            assert_explicit_consent_for_load(&installed, &user_dirs, project.path(), &mut lock);
        assert_eq!(
            prompt,
            "Allow these egress hosts for provider source github.com/carina-rs/carina-provider-aws? [y/N] "
        );
    }

    #[test]
    fn load_identity_uses_user_record_signer_instead_of_lock_signer() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "carina-rs/aws";
        let http = signed_registry_http(SIGNED_FIXTURE_BUNDLE, 200);
        let mut lock = LockFile::default();
        resolve_provider_with_http(
            &user_dirs,
            project.path(),
            &provider_source(source),
            SIGNED_FIXTURE_VERSION,
            "aws",
            &mut lock,
            &http,
        )
        .unwrap();
        lock.provider[0].registry.as_mut().unwrap().signature =
            RegistrySignatureProtection::Required(SignerPinState::Current(CurrentSignerPins {
                source: SourcePin {
                    oidc_issuer: "https://token.actions.githubusercontent.com".into(),
                    repository_owner_id: "260157389".into(),
                    repository_id: "123".into(),
                },
                workflows: WorkflowPins::Stable(WorkflowPin("release.yml".into())),
            }));
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, None);
        config.name = "aws".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();
        let load = load_for_consent_test(&installed, &user_dirs);
        assert!(
            load.carina_rs_signed().is_none(),
            "a lock signer cannot replace verified user evidence"
        );
    }

    #[test]
    fn third_party_remote_without_user_trust_is_untrusted_and_loads() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = "github.com/example/provider-widget";
        let version = "1.2.3";
        let bytes = b"third-party provider";
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, bytes).unwrap();
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "widget".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: None,
            },
            sha256: sha256_bytes(bytes),
            registry: None,
        });
        lock.save(&provider_lock_path(project.path())).unwrap();
        let mut config = provider_config(source, None);
        config.name = "widget".into();
        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &config.loading_projection(),
        )
        .unwrap();

        let class = block_on(installed.load_with(&user_dirs, |verified| async move {
            Ok::<_, std::convert::Infallible>(verified.identity().trust().is_carina_rs_signed())
        }))
        .unwrap();

        assert!(!class);
    }

    #[test]
    fn find_installed_provider_ignores_stale_native_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "0.1.0";

        let mut lock = LockFile::default();
        lock.upsert(github_release_entry(source, version));
        lock.save(&provider_lock_path(base)).unwrap();

        let native_path = base
            .join(".carina")
            .join("providers")
            .join(source)
            .join(version)
            .join("carina-provider-awscc");
        fs::create_dir_all(native_path.parent().unwrap()).unwrap();
        fs::write(&native_path, b"stale native provider").unwrap();

        let error = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &provider_config(source, None).loading_projection(),
        )
        .expect_err("a stale native cache entry must not count as an installed provider");

        assert!(error.to_string().contains("artifact is missing"), "{error}");
        assert!(error.to_string().contains("carina init"), "{error}");
    }

    #[test]
    fn missing_revision_artifact_reports_the_consulted_lock_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let revision = "main";
        let resolved_sha = TEST_COMMIT_SHA;
        let lock_path = base.join("carina-providers.lock");
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(source, revision, resolved_sha));
        lock.save(&lock_path).unwrap();

        let error = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &provider_config(source, Some(revision)).loading_projection(),
        )
        .expect_err("the locked revision artifact was deliberately not installed");
        let rendered = error.to_string();

        assert!(
            rendered.contains(&format!("Run `carina init {}`", base.display())),
            "{rendered}"
        );
        assert!(
            rendered.contains(&lock_path.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("revision main"), "{rendered}");
        assert!(
            rendered.contains(&format!("resolved_sha {TEST_COMMIT_SHA}")),
            "{rendered}"
        );
        assert!(!rendered.contains("lock is stale"), "{rendered}");
        assert!(!rendered.contains("carina init --upgrade"), "{rendered}");
    }

    #[test]
    fn missing_locked_artifact_init_hint_uses_project_dir_and_omits_dot() {
        let pin = LockedProviderPin::Revision {
            revision: "main".into(),
            resolved_sha: commit_sha(TEST_COMMIT_SHA),
            artifact_id: artifact_id(42),
        };
        let nested = missing_locked_artifact_error(Path::new("infra/foo"), &pin, Some("main"));
        assert!(
            nested.contains("Run `carina init infra/foo` to install"),
            "{nested}"
        );
        assert!(
            nested.contains("Consulted infra/foo/carina-providers.lock"),
            "{nested}"
        );

        let default = missing_locked_artifact_error(Path::new("."), &pin, None);
        assert!(default.contains("Run `carina init`"), "{default}");
        assert!(
            default.contains("Consulted ./carina-providers.lock"),
            "{default}"
        );
        assert!(!default.contains("carina init ."), "{default}");
        assert!(!default.contains("in ."), "{default}");
    }

    #[test]
    fn missing_github_release_artifact_reports_the_consulted_lock_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let version = "1.2.3";
        let constraint = "^1.0";
        let lock_path = base.join("carina-providers.lock");
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "awscc".into(),
            kind: LockEntryKind::GithubRelease {
                source: github_source(source),
                version: Version::parse(version).unwrap(),
                tag: ReleaseTag::from_lock(format!("v{version}")),
                asset_id: release_asset_id(42),
                constraint: Some(constraint.into()),
            },
            sha256: "abc".into(),
            registry: None,
        });
        lock.save(&lock_path).unwrap();

        let error = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &provider_config(source, None).loading_projection(),
        )
        .expect_err("the locked version artifact was deliberately not installed");
        let rendered = error.to_string();

        assert!(
            rendered.contains(&format!("Run `carina init {}`", base.display())),
            "{rendered}"
        );
        assert!(
            rendered.contains(&lock_path.display().to_string()),
            "{rendered}"
        );
        assert!(rendered.contains("GitHub release 1.2.3"), "{rendered}");
        assert!(rendered.contains("tag v1.2.3"), "{rendered}");
        assert!(rendered.contains("constraint ^1.0"), "{rendered}");
        assert!(!rendered.contains("lock is stale"), "{rendered}");
        assert!(!rendered.contains("carina init --upgrade"), "{rendered}");
    }

    #[test]
    fn locked_version_provenance_renders_with_and_without_a_constraint() {
        let render = |constraint: Option<&str>, project_dir: &Path| {
            ProviderArtifactProvenance::LockFile {
                project_dir: project_dir.to_path_buf(),
                pin: LockedProviderPin::Version {
                    version: "1.2.3".into(),
                    constraint: constraint.map(str::to_string),
                },
            }
            .to_string()
        };

        assert_eq!(
            render(None, Path::new("project")),
            "provider resolved from project/carina-providers.lock (version 1.2.3); if this lock is stale, run `carina init --upgrade project`"
        );
        assert_eq!(
            render(Some("^1.0"), Path::new("project")),
            "provider resolved from project/carina-providers.lock (version 1.2.3, constraint ^1.0); if this lock is stale, run `carina init --upgrade project`"
        );
        assert_eq!(
            render(None, Path::new(".")),
            "provider resolved from ./carina-providers.lock (version 1.2.3); if this lock is stale, run `carina init --upgrade`"
        );
    }

    #[test]
    fn locked_registry_revision_provenance_renders_revision_and_version() {
        let provenance = ProviderArtifactProvenance::LockFile {
            project_dir: PathBuf::from("project"),
            pin: LockedProviderPin::RegistryRevision {
                revision: "main".into(),
                version: "0.0.0-main.10.bbb".into(),
            },
        };

        assert_eq!(
            provenance.to_string(),
            "provider resolved from project/carina-providers.lock (registry revision main, version 0.0.0-main.10.bbb); if this lock is stale, run `carina init --upgrade project`"
        );
    }

    #[test]
    fn find_installed_provider_registry_revision_uses_version_cache_path() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let source = "carina-rs/aws";
        let version = "0.0.0-main.10.bbb";
        let wasm_path = cache_path_wasm(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &source_key(source),
            version,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, b"registry revision wasm").unwrap();

        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::RegistryRevision {
                source: registry_source(source),
                revision: "main".into(),
                version: version.into(),
            },
            sha256: sha256_file(&carina_core::paths::ResolvedPath::new(&wasm_path).unwrap())
                .unwrap(),
            registry: None,
        });
        lock.save(&base.join("carina-providers.lock")).unwrap();
        let config = provider_config(source, Some("main"));

        assert_eq!(
            find_installed_provider(
                &carina_core::paths::ResolvedPath::new(base).unwrap(),
                &config.loading_projection()
            )
            .unwrap()
            .path()
            .as_path(),
            wasm_path.as_path()
        );
    }

    #[test]
    fn revision_install_load_error_carries_stale_lock_provenance() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let source = "github.com/carina-rs/carina-provider-awscc";
        let revision = "main";
        let resolved_sha = commit_sha(TEST_COMMIT_SHA);
        let wasm_path = crate::revision_resolver::cache_path_revision(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &github_source(source),
            &resolved_sha,
        );
        fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        fs::write(&wasm_path, b"stale provider wasm").unwrap();

        let mut lock = LockFile::default();
        let mut entry = revision_entry(source, revision, resolved_sha.as_str());
        entry.sha256 =
            sha256_file(&carina_core::paths::ResolvedPath::new(&wasm_path).unwrap()).unwrap();
        lock.upsert(entry);
        lock.save(&base.join("carina-providers.lock")).unwrap();

        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &provider_config(source, Some(revision)).loading_projection(),
        )
        .expect("revision provider should resolve");
        assert_eq!(installed.path().as_path(), wasm_path.as_path());
        let error = installed.with_load_error(io::Error::other(
            "Failed to instantiate WASM component (HTTP)",
        ));
        assert!(
            std::error::Error::source(&error).is_none(),
            "the self-contained Display contract must not expose the rendered child again"
        );
        let rendered = error.to_string();

        assert!(rendered.starts_with("Failed to instantiate WASM component (HTTP)"));
        assert!(rendered.contains(&format!("Artifact: {}", wasm_path.display())));
        assert!(rendered.contains("provider resolved from"));
        assert!(rendered.contains("carina-providers.lock"));
        assert!(rendered.contains("revision main"));
        assert!(rendered.contains(&format!("resolved_sha {TEST_COMMIT_SHA}")));
        assert!(rendered.contains("if this lock is stale"));
        assert!(rendered.contains("carina init --upgrade"));
    }

    #[tokio::test]
    async fn installed_provider_loader_receives_host_configured_name() {
        let user_dirs = carina_core::TestUserDirs::new();
        let tmp = tempfile::tempdir().unwrap();
        let provider_path = tmp.path().join("provider.wasm");
        fs::write(&provider_path, b"fixture").unwrap();
        let installed = InstalledProvider::file_source(
            WasmArtifactPath::new(provider_path.clone(), "aws").unwrap(),
            "aws".to_string(),
            local_file_source(&provider_path),
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
        )
        .unwrap();

        let (loaded_bytes, configured_name) = installed
            .load_with(&user_dirs, |verified| async move {
                Ok::<_, std::convert::Infallible>((
                    verified.bytes().as_bytes().to_vec(),
                    verified.identity().configured_name().to_string(),
                ))
            })
            .await
            .unwrap();

        assert_eq!(loaded_bytes, b"fixture");
        assert_eq!(configured_name, "aws");
    }

    #[test]
    fn file_install_load_error_cannot_claim_the_provider_lock_is_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let source_path = base.join("local-provider.wasm");
        fs::write(&source_path, b"local provider wasm").unwrap();
        let source = format!("file://{}", source_path.display());
        let installed_path = base.join(".carina/providers/file/local-provider/local-provider.wasm");
        fs::create_dir_all(installed_path.parent().unwrap()).unwrap();
        fs::write(&installed_path, b"installed local provider wasm").unwrap();

        let installed = find_installed_provider(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &provider_config(&source, None).loading_projection(),
        )
        .expect("file provider should resolve");
        assert_eq!(installed.path().as_path(), installed_path);
        let rendered = installed
            .with_load_error("Failed to instantiate WASM component (HTTP)")
            .to_string();

        assert!(rendered.contains(&format!("Artifact: {}", installed_path.display())));
        assert!(rendered.contains(&format!("provider resolved from {source}")));
        assert!(rendered.contains("not controlled by carina-providers.lock"));
        assert!(!rendered.contains("if this lock is stale"));
        assert!(!rendered.contains("carina init --upgrade"));
    }

    // --- Issue #2026: lock vs .crn mismatch must error without --upgrade ---

    fn versioned_config(source: &str, constraint: &str) -> ProviderConfig {
        ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "awscc".into(),
            source: Some(source.parse().unwrap()),
            version: Some(
                carina_core::version_constraint::VersionConstraint::parse(constraint).unwrap(),
            ),
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
            attributes: Default::default(),
            default_tags: Default::default(),
        }
    }

    const SRC: &str = "github.com/carina-rs/carina-provider-awscc";

    #[test]
    fn check_mismatch_detects_constraint_unsatisfied() {
        let mut lock = LockFile::default();
        lock.upsert(github_release_entry(SRC, "0.5.2"));
        let cfg = versioned_config(SRC, "~0.6.0");

        let err = super::check_lock_mismatch(
            &[cfg.loading_projection()],
            &lock,
            LockMode::Normal,
            &carina_core::paths::ResolvedPath::new(Path::new("infra/foo")).unwrap(),
        )
        .expect_err("lock version 0.5.2 does not satisfy ~0.6.0 — must error");
        assert!(err.to_string().contains("awscc"), "{err}");
        assert!(err.to_string().contains("0.5.2"), "{err}");
        assert!(err.to_string().contains("~0.6.0"), "{err}");
        assert!(err.to_string().contains("--upgrade"), "{err}");
        assert!(
            err.to_string()
                .contains("`carina init --upgrade infra/foo`"),
            "{err}"
        );
    }

    #[test]
    fn check_mismatch_detects_version_to_revision_switch() {
        let mut lock = LockFile::default();
        lock.upsert(github_release_entry(SRC, "0.5.2"));
        let cfg = provider_config(SRC, Some("main"));

        let err = check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal)
            .expect_err(".crn revision vs lock version must error");
        assert!(err.to_string().contains("awscc"), "{err}");
        assert!(err.to_string().contains("revision"), "{err}");
        assert!(err.to_string().contains("version"), "{err}");
        assert!(err.to_string().contains("--upgrade"), "{err}");
    }

    #[test]
    fn check_mismatch_accepts_matching_registry_revision_version_lock() {
        let source = "carina-rs/aws";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::RegistryRevision {
                source: registry_source(source),
                revision: "main".into(),
                version: "0.0.0-main.1.aaa".into(),
            },
            sha256: "abc".into(),
            registry: None,
        });
        let cfg = provider_config(source, Some("main"));

        assert!(check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal).is_ok());
    }

    #[test]
    fn check_mismatch_detects_registry_revision_change_in_version_lock() {
        let source = "carina-rs/aws";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::RegistryRevision {
                source: registry_source(source),
                revision: "dev".into(),
                version: "0.0.0-dev.1.aaa".into(),
            },
            sha256: "abc".into(),
            registry: None,
        });
        let cfg = provider_config(source, Some("main"));

        let err = check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal)
            .expect_err(".crn registry revision changed vs lock — must error");
        assert!(err.to_string().contains("revision = 'dev'"), "{err}");
        assert!(err.to_string().contains("revision = 'main'"), "{err}");
    }

    #[test]
    fn check_mismatch_detects_registry_revision_lock_when_revision_dropped_from_crn() {
        let source = "carina-rs/aws";
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "aws".into(),
            kind: LockEntryKind::RegistryRevision {
                source: registry_source(source),
                revision: "main".into(),
                version: "0.0.0-main.10.bbb".into(),
            },
            sha256: "abc".into(),
            registry: None,
        });
        let cfg = provider_config(source, None);

        let err = check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal)
            .expect_err(".crn dropped registry revision but lock still has one - must error");
        assert!(err.to_string().contains("aws"), "{err}");
        assert!(err.to_string().contains("revision = 'main'"), "{err}");
        assert!(
            err.to_string()
                .contains("(no revision, no version constraint"),
            "{err}"
        );
        assert!(err.to_string().contains("--upgrade"), "{err}");
    }

    #[test]
    fn check_mismatch_accepts_plain_version_lock_when_crn_has_no_revision_or_version() {
        let source = "carina-rs/aws";
        let mut lock = LockFile::default();
        lock.upsert(version_entry(source, "0.5.0"));
        let cfg = provider_config(source, None);

        assert!(check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal).is_ok());
    }

    #[test]
    fn check_mismatch_detects_revision_to_version_switch() {
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(SRC, "main", TEST_COMMIT_SHA));
        let cfg = versioned_config(SRC, "~0.5.0");

        let err = check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal)
            .expect_err(".crn version vs lock revision must error");
        assert!(err.to_string().contains("awscc"), "{err}");
        assert!(err.to_string().contains("--upgrade"), "{err}");
    }

    #[test]
    fn check_mismatch_detects_revision_change() {
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(SRC, "main", TEST_COMMIT_SHA));
        let cfg = provider_config(SRC, Some("develop"));

        let err = check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal)
            .expect_err(".crn revision changed vs lock — must error");
        assert!(err.to_string().contains("awscc"), "{err}");
        assert!(err.to_string().contains("main"), "{err}");
        assert!(err.to_string().contains("develop"), "{err}");
        assert!(err.to_string().contains("--upgrade"), "{err}");
    }

    /// Adding a new provider not in the lock is fine in Normal mode — that's
    /// the expected first-time flow.
    #[test]
    fn check_mismatch_allows_new_provider_in_normal_mode() {
        let lock = LockFile::default();
        let cfg = provider_config(SRC, Some("main"));
        assert!(check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal).is_ok());
    }

    /// In `--locked` mode, a provider missing from the lock is an error (the
    /// lock is supposed to be the full source of truth, matching `cargo --locked`).
    #[test]
    fn check_mismatch_rejects_new_provider_in_locked_mode() {
        let lock = LockFile::default();
        let cfg = provider_config(SRC, Some("main"));

        let err = check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Locked)
            .expect_err("--locked must error when a provider is missing from the lock");
        assert!(err.to_string().contains("awscc"), "{err}");
        assert!(err.to_string().contains("locked"), "{err}");
    }

    /// Happy path: lock matches .crn exactly → no error.
    #[test]
    fn check_mismatch_accepts_matching_version() {
        let mut lock = LockFile::default();
        lock.upsert(github_release_entry(SRC, "0.5.2"));
        let cfg = versioned_config(SRC, "~0.5.0");

        assert!(check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal).is_ok());
    }

    #[test]
    fn check_mismatch_accepts_matching_revision() {
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(SRC, "main", TEST_COMMIT_SHA));
        let cfg = provider_config(SRC, Some("main"));

        assert!(check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal).is_ok());
    }

    /// .crn without a version constraint and lock with a pinned version is OK
    /// (no constraint means "accept whatever is locked").
    #[test]
    fn check_mismatch_accepts_unconstrained_version_config() {
        let mut lock = LockFile::default();
        lock.upsert(github_release_entry(SRC, "0.5.2"));
        let cfg = provider_config(SRC, None);

        assert!(check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal).is_ok());
    }

    /// .crn without revision but lock in revision mode is a mismatch — the
    /// user dropped `revision = '...'` from their config and `.crn` now
    /// implies version mode, but the lock still pins a git revision.
    #[test]
    fn check_mismatch_detects_revision_dropped_from_crn() {
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(SRC, "main", TEST_COMMIT_SHA));
        let cfg = provider_config(SRC, None); // no revision, no version

        let err = check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal)
            .expect_err(".crn lost its revision but lock still has one — must error");
        assert!(err.to_string().contains("awscc"), "{err}");
        assert!(err.to_string().contains("main"), "{err}");
        assert!(err.to_string().contains("--upgrade"), "{err}");
    }

    /// End-to-end: `resolve_all` in Normal mode with a stale lock errors
    /// *before* doing any network or filesystem work, and leaves the existing
    /// lock file untouched. That's the invariant the whole fix is built on.
    #[test]
    fn resolve_all_errors_on_mismatch_without_touching_lock() {
        let user_dirs = carina_core::TestUserDirs::new();
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let lock_path = base.join("carina-providers.lock");

        // Pre-existing lock: revision mode.
        let mut lock = LockFile::default();
        lock.upsert(revision_entry(SRC, "main", TEST_COMMIT_SHA));
        lock.save(&lock_path).unwrap();
        let before = fs::read_to_string(&lock_path).unwrap();

        // .crn now wants a version — should error, not fall through to a
        // network fetch, and not rewrite the lock.
        let providers = vec![versioned_config(SRC, "~0.5.0")];
        let install_lock =
            ProviderInstallLock::acquire(&carina_core::paths::ResolvedPath::new(base).unwrap())
                .unwrap();
        let err = resolve_all(
            &user_dirs,
            &install_lock,
            &loading_configs(&providers),
            LockMode::Normal,
        )
        .expect_err("mismatched lock must abort resolve_all");
        assert!(err.to_string().contains("--upgrade"), "{err}");

        let after = fs::read_to_string(&lock_path).unwrap();
        assert_eq!(before, after, "lock must be untouched on mismatch error");
    }

    /// file:// providers skip the lock-mismatch check — their `sha256` is
    /// refreshed on every `init` by design.
    #[test]
    fn check_mismatch_skips_file_sources() {
        let mut lock = LockFile::default();
        lock.upsert(LockEntry {
            name: "test".into(),
            kind: LockEntryKind::File {
                source: test_file_source("file:///tmp/provider.wasm"),
            },
            sha256: "abc".into(),
            registry: None,
        });
        let cfg = ProviderConfig::<carina_core::resource::NoPlaceholder> {
            name: "test".into(),
            source: Some("file:///tmp/provider.wasm".parse().unwrap()),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
            attributes: Default::default(),
            default_tags: Default::default(),
        };
        assert!(check_lock_mismatch(&loading_configs(&[cfg]), &lock, LockMode::Normal).is_ok());
    }
}

#[cfg(test)]
mod credential_format_tests {
    use super::*;
    #[test]
    fn signed_provider_credentials_record_without_prompt() {
        let load = crate::credential_tests::signed_credential_load();
        let declaration = crate::VerifiedCredentialDeclaration::read(&load).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let project = ResolvedPath::new(directory.path()).unwrap();
        let mut lock = LockFile::from_toml_str(&format!("version = 6\n[[provider]]\nname = 'aws'\nsource = {:?}\nmode = 'release'\nversion = '0.1.0'\ntag = 'v0.1.0'\nasset_id = 42\nsha256 = {:?}\n", declaration.source().to_string(), declaration.sha256().as_str()), &directory.path().join("carina-providers.lock")).unwrap();
        let accepted = crate::AcceptedCredentialSources::parse_os(&[], None, &project).unwrap();
        initialize_credentials(
            &project,
            declaration.clone(),
            load.carina_rs_signed(),
            &LockFile::default(),
            &mut lock,
            LockMode::Normal,
            &accepted,
            &[declaration],
        )
        .unwrap();
        assert!(lock.to_toml_string().unwrap().contains("carina-rs-signed"));
    }
}
