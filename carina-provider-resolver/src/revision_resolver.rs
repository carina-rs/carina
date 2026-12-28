//! Resolve provider binaries from GitHub Actions CI artifacts by git revision.

use carina_core::paths::ResolvedPath;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use carina_core::UserDirs;
use carina_core::hint::ProjectCommand;
use carina_core::provider_source::{GithubSource, RemoteSourceKey};
use sha2::{Digest, Sha256};

#[cfg(test)]
use crate::github::GithubWorkflowRunsResponse;
use crate::github::{
    FetchedLocation, GithubApi, GithubApiError, GithubArtifactResponse, GithubHttp,
    GithubWorkflowRunResponse, UreqGithubHttp, byte_size_label,
};
use crate::github_location::{ArtifactId, CommitSha, GitRef, RepoSlug, WorkflowRunId};
use crate::install_lock::{
    GlobalArtifactPath, GuardedLockFile, ProviderInstallLock, StagedArtifact,
    global_cache_artifact_path, install_global_artifact_atomically,
};
use crate::provider_resolver::{LockMode, WasmArtifactPath};
use crate::user_trust::CacheReusePermit;
use crate::verified_artifact::{
    ArtifactPin, DownloadedArtifact, GithubRevisionDownloadLocation, RevisionArtifactPin,
    VerifiedArtifact, VerifiedArtifactError, lookup_revision_artifact_pin,
    record_verified_revision_origin_download, revision_entry_removal_consent_notice,
};
#[cfg(test)]
use crate::verified_artifact::{publish_revision_download, revision_artifact_replacement_remedy};

/// GitHub Actions artifact metadata (subset used by the resolver).
struct Artifact {
    id: ArtifactId,
    name: String,
    expired: bool,
    size_in_bytes: Option<u64>,
}

#[derive(Debug)]
enum ArtifactDownloadError {
    MissingOrGone(String),
    Authentication(String),
    RateLimited(String),
    ResponseBodyTooLarge(String),
    Other(String),
}

impl ArtifactDownloadError {
    fn from_github(error: GithubApiError) -> Self {
        let message = error.to_string();
        match error {
            GithubApiError::Status {
                status: 404 | 410, ..
            } => Self::MissingOrGone(message),
            GithubApiError::Authentication(_)
            | GithubApiError::Status {
                status: 401 | 403, ..
            } => Self::Authentication(message),
            GithubApiError::RateLimited { .. } => Self::RateLimited(message),
            GithubApiError::ResponseBodyTooLarge { .. } => Self::ResponseBodyTooLarge(message),
            _ => Self::Other(message),
        }
    }

    fn is_missing_or_gone(&self) -> bool {
        matches!(self, Self::MissingOrGone(_))
    }

    fn is_retryable(&self) -> bool {
        matches!(self, Self::RateLimited(_) | Self::Other(_))
    }

    #[cfg(test)]
    fn missing_or_gone(status: u16) -> Self {
        Self::MissingOrGone(format!(
            "GitHub API returned status {status} when downloading artifact"
        ))
    }
}

impl fmt::Display for ArtifactDownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingOrGone(message)
            | Self::Authentication(message)
            | Self::RateLimited(message)
            | Self::ResponseBodyTooLarge(message)
            | Self::Other(message) => formatter.write_str(message),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WorkflowRunRejectionReason {
    MissingEvent,
    EventIsNotPush,
    MissingHeadRepository,
    HeadRepositoryMismatch,
    MissingHeadSha,
    HeadShaMismatch,
}

impl fmt::Display for WorkflowRunRejectionReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MissingEvent => "event is missing",
            Self::EventIsNotPush => "event is not push",
            Self::MissingHeadRepository => "head repository is missing",
            Self::HeadRepositoryMismatch => "head repository does not match the source repository",
            Self::MissingHeadSha => "head SHA is missing",
            Self::HeadShaMismatch => "head SHA does not match the requested SHA",
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct WorkflowRunRejection {
    run_id: WorkflowRunId,
    event: Option<String>,
    head_repository: Option<String>,
    head_sha: Option<CommitSha>,
    reason: WorkflowRunRejectionReason,
}

impl fmt::Display for WorkflowRunRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let event = self.event.as_deref().unwrap_or("<missing>");
        let head_repository = self.head_repository.as_deref().unwrap_or("<missing>");
        let head_sha = self
            .head_sha
            .as_ref()
            .map(CommitSha::as_str)
            .unwrap_or("<missing>");
        write!(
            formatter,
            "run {} (event: {event}, head repository: {head_repository}, head SHA: {head_sha}) [{}]",
            self.run_id, self.reason
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
struct WorkflowRunSelection {
    expected_repository: String,
    eligible_run_ids: Vec<WorkflowRunId>,
    rejected_runs: Vec<WorkflowRunRejection>,
}

impl WorkflowRunSelection {
    fn into_eligible_run_ids(self) -> Result<Vec<WorkflowRunId>, NoEligibleWorkflowRuns> {
        if self.eligible_run_ids.is_empty() {
            Err(NoEligibleWorkflowRuns {
                expected_repository: self.expected_repository,
                rejected_runs: self.rejected_runs,
            })
        } else {
            Ok(self.eligible_run_ids)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct NoEligibleWorkflowRuns {
    expected_repository: String,
    rejected_runs: Vec<WorkflowRunRejection>,
}

impl fmt::Display for NoEligibleWorkflowRuns {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rejected_runs = if self.rejected_runs.is_empty() {
            "(none)".to_string()
        } else {
            self.rejected_runs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        };
        write!(
            formatter,
            "Only push runs from {} are used. Rejected runs: {rejected_runs}.",
            self.expected_repository
        )
    }
}

fn filter_workflow_runs(
    source: &GithubSource,
    sha: &CommitSha,
    workflow_runs: Vec<GithubWorkflowRunResponse>,
) -> WorkflowRunSelection {
    let expected_repository = format!("{}/{}", source.owner(), source.repo());
    let mut eligible_run_ids = Vec::new();
    let mut rejected_runs = Vec::new();

    for run in workflow_runs {
        let head_repository = run
            .head_repository
            .and_then(|repository| repository.full_name);
        let head_sha = run.head_sha;
        let reason = match run.event.as_deref() {
            None => Some(WorkflowRunRejectionReason::MissingEvent),
            Some(event) if event != "push" => Some(WorkflowRunRejectionReason::EventIsNotPush),
            Some(_) => match head_repository.as_deref() {
                None => Some(WorkflowRunRejectionReason::MissingHeadRepository),
                Some(repository) if !repository.eq_ignore_ascii_case(&expected_repository) => {
                    Some(WorkflowRunRejectionReason::HeadRepositoryMismatch)
                }
                Some(_) => match head_sha.as_ref() {
                    None => Some(WorkflowRunRejectionReason::MissingHeadSha),
                    Some(run_sha) if run_sha != sha => {
                        Some(WorkflowRunRejectionReason::HeadShaMismatch)
                    }
                    Some(_) => None,
                },
            },
        };

        match reason {
            Some(reason) => rejected_runs.push(WorkflowRunRejection {
                run_id: run.id,
                event: run.event,
                head_repository,
                head_sha,
                reason,
            }),
            None => eligible_run_ids.push(run.id),
        }
    }

    WorkflowRunSelection {
        expected_repository,
        eligible_run_ids,
        rejected_runs,
    }
}

/// Obtain a GitHub token for API authentication.
///
/// Tries `GITHUB_TOKEN` env var first, then falls back to `gh auth token`.
pub fn get_github_token() -> Result<String, String> {
    carina_core::github_auth::get_github_token().map_err(|error| error.to_string())
}

/// Resolve a git ref (branch, tag, or SHA) to a full commit SHA.
pub fn resolve_ref_to_sha(
    source: &GithubSource,
    revision: &str,
    token: &str,
) -> Result<CommitSha, String> {
    let http = UreqGithubHttp::default();
    let api = GithubApi::new(&http, Some(token));
    resolve_ref_to_sha_with_api(source, revision, &api)
}

fn resolve_ref_to_sha_with_api<H: GithubHttp + ?Sized>(
    source: &GithubSource,
    revision: &str,
    api: &GithubApi<'_, H>,
) -> Result<CommitSha, String> {
    let (repo, git_ref) = validate_revision_location(source, revision)?;
    resolve_typed_ref_to_sha(source, revision, &repo, &git_ref, api)
}

fn validate_revision_location(
    source: &GithubSource,
    revision: &str,
) -> Result<(RepoSlug, GitRef), String> {
    let repo = RepoSlug::try_from(source).map_err(|error| error.to_string())?;
    let git_ref = GitRef::new(revision.to_string()).map_err(|error| error.to_string())?;
    Ok((repo, git_ref))
}

fn resolve_typed_ref_to_sha<H: GithubHttp + ?Sized>(
    source: &GithubSource,
    revision: &str,
    repo: &RepoSlug,
    git_ref: &GitRef,
    api: &GithubApi<'_, H>,
) -> Result<CommitSha, String> {
    api.commit(repo, git_ref)
        .map_err(|error| format!("Failed to resolve revision '{revision}' for {source}: {error}"))
}

/// Find eligible successful workflow runs for a given commit SHA.
/// Returns same-repository push run IDs newest-first, matching GitHub's default ordering.
///
/// Multiple workflows may run on the same commit (e.g. `ci.yml` and `docs.yml`
/// both triggered on push to main). The caller inspects artifacts from every
/// run to find the unique WASM entry — see
/// [`select_artifact_from_runs`].
fn find_workflow_run_ids<H: GithubHttp + ?Sized>(
    source: &GithubSource,
    repo: &RepoSlug,
    sha: &CommitSha,
    api: &GithubApi<'_, H>,
) -> Result<Vec<WorkflowRunId>, String> {
    let workflow_runs = api
        .workflow_runs(repo, sha)
        .map_err(|error| format!("Failed to fetch workflow runs for {source}@{sha}: {error}"))?;
    filter_workflow_runs(source, sha, workflow_runs)
        .into_eligible_run_ids()
        .map_err(|error| {
            format!("No eligible successful workflow runs found for {source}@{sha}. {error}")
        })
}

/// Fetch the artifacts list for a single workflow run.
fn fetch_run_artifacts<H: GithubHttp + ?Sized>(
    repo: &RepoSlug,
    run_id: WorkflowRunId,
    api: &GithubApi<'_, H>,
) -> Result<Vec<Artifact>, String> {
    api.run_artifacts(repo, run_id)
        .map(|artifacts| {
            artifacts
                .into_iter()
                .map(
                    |GithubArtifactResponse {
                         id,
                         name,
                         expired,
                         size_in_bytes,
                     }| Artifact {
                        id,
                        name,
                        expired,
                        size_in_bytes,
                    },
                )
                .collect()
        })
        .map_err(|error| format!("Failed to fetch artifacts for run {run_id}: {error}"))
}

#[derive(Debug)]
struct WasmZipEntry {
    name: String,
    bytes: Vec<u8>,
}

#[derive(Debug)]
struct RevisionArtifactDownload {
    zip_data: Vec<u8>,
    location: GithubRevisionDownloadLocation,
}

impl RevisionArtifactDownload {
    fn from_fetched(
        zip_data: Vec<u8>,
        location: FetchedLocation<GithubRevisionDownloadLocation>,
    ) -> Self {
        Self {
            zip_data,
            location: location.into_inner(),
        }
    }

    fn validate(self, source: &GithubSource, artifact_id: ArtifactId) -> Result<Self, String> {
        let expected_repo = RepoSlug::try_from(source).map_err(|error| error.to_string())?;
        if self.location.repo() != &expected_repo || self.location.artifact_id() != artifact_id {
            return Err(format!(
                "GitHub artifact download location does not match requested artifact {artifact_id} for {source}"
            ));
        }
        Ok(self)
    }

    fn into_parts(self) -> (Vec<u8>, GithubRevisionDownloadLocation) {
        (self.zip_data, self.location)
    }
}

trait IntoRevisionArtifactDownload {
    fn into_revision_artifact_download(
        self,
        source: &GithubSource,
        artifact_id: ArtifactId,
    ) -> Result<RevisionArtifactDownload, String>;
}

impl IntoRevisionArtifactDownload for RevisionArtifactDownload {
    fn into_revision_artifact_download(
        self,
        source: &GithubSource,
        artifact_id: ArtifactId,
    ) -> Result<RevisionArtifactDownload, String> {
        self.validate(source, artifact_id)
    }
}

#[cfg(test)]
impl IntoRevisionArtifactDownload for Vec<u8> {
    fn into_revision_artifact_download(
        self,
        source: &GithubSource,
        artifact_id: ArtifactId,
    ) -> Result<RevisionArtifactDownload, String> {
        let repo = RepoSlug::try_from(source).map_err(|error| error.to_string())?;
        RevisionArtifactDownload::from_fetched(
            self,
            FetchedLocation::for_test(GithubRevisionDownloadLocation::new(repo, artifact_id)),
        )
        .validate(source, artifact_id)
    }
}

const MAX_WASM_ENTRY_DECOMPRESSED_SIZE: u64 = 256 * 1024 * 1024;
const MAX_ARTIFACT_ZIP_COMPRESSED_SIZE: u64 = 512 * 1024 * 1024;

fn wasm_entries(zip_data: Vec<u8>) -> Result<Vec<WasmZipEntry>, String> {
    wasm_entries_with_limit(zip_data, MAX_WASM_ENTRY_DECOMPRESSED_SIZE)
}

fn wasm_entries_with_limit(
    zip_data: Vec<u8>,
    decompressed_size_limit: u64,
) -> Result<Vec<WasmZipEntry>, String> {
    let cursor = io::Cursor::new(zip_data);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|error| format!("Failed to open artifact ZIP: {error}"))?;
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let file = archive
            .by_index(index)
            .map_err(|error| format!("Failed to read ZIP entry: {error}"))?;
        if file.is_dir() || !file.name().ends_with(".wasm") {
            continue;
        }
        let name = file.name().to_string();
        let limit_label = byte_size_label(decompressed_size_limit);
        if file.size() > decompressed_size_limit {
            return Err(format!(
                "WASM entry '{name}' declares a decompressed size of {} bytes, which exceeds the {limit_label} limit",
                file.size()
            ));
        }
        let mut bytes = Vec::new();
        file.take(decompressed_size_limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| format!("Failed to read WASM entry '{name}': {error}"))?;
        if bytes.len() as u64 > decompressed_size_limit {
            return Err(format!(
                "WASM entry '{name}' decompressed data exceeds the {limit_label} limit"
            ));
        }
        entries.push(WasmZipEntry { name, bytes });
    }
    Ok(entries)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockedArtifactOperation {
    Inspect,
    Download,
}

impl LockedArtifactOperation {
    fn verb(self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::Download => "download",
        }
    }
}

mod revision_artifact_selection {
    use super::*;

    #[derive(Clone, Copy)]
    pub(super) enum RevisionArtifactPinState {
        Pinned,
        Unpinned,
        UnpinnedUpgrade,
    }

    impl RevisionArtifactPinState {
        pub(super) fn new(is_pinned: bool, mode: LockMode) -> Self {
            match (is_pinned, mode) {
                (true, LockMode::Normal | LockMode::Locked | LockMode::Upgrade) => Self::Pinned,
                (false, LockMode::Normal | LockMode::Locked) => Self::Unpinned,
                (false, LockMode::Upgrade) => Self::UnpinnedUpgrade,
            }
        }

        fn expired_artifact_remedy(self, project_dir: &ResolvedPath) -> String {
            let init = ProjectCommand::for_display_path("init", project_dir.display());
            let upgrade = ProjectCommand::for_display_path("init --upgrade", project_dir.display());
            match self {
                Self::Pinned => {
                    let consent_notice =
                        revision_entry_removal_consent_notice(project_dir.display());
                    format!(
                        "After pushing or choosing a new commit, run `{upgrade}`. \
                         If the rebuilt artifact differs from the pinned sha256, remove this provider's \
                         entry from carina-providers.lock and run `{init}`. {consent_notice}"
                    )
                }
                Self::Unpinned => format!("Then run `{init}` again."),
                Self::UnpinnedUpgrade => format!("After that, run `{upgrade}` again."),
            }
        }
    }

    /// A GitHub artifact selected by inspecting its ZIP contents.
    ///
    /// Its fields and constructor stay private to this module, so an arbitrary
    /// artifact ID cannot acquire selected-artifact provenance.
    #[derive(Debug)]
    pub(super) struct SelectedRevisionArtifact {
        download_location: GithubRevisionDownloadLocation,
        wasm_bytes: Vec<u8>,
        recovery: Option<RevisionArtifactRecovery>,
    }

    #[derive(Debug)]
    pub(super) struct RevisionArtifactRecovery {
        artifact_id: ArtifactId,
        reason: String,
    }

    impl RevisionArtifactRecovery {
        pub(super) fn unavailable(artifact_id: ArtifactId) -> Self {
            Self {
                artifact_id,
                reason: "was unavailable".to_string(),
            }
        }

        pub(super) fn different_commit(
            artifact_id: ArtifactId,
            actual_sha: &CommitSha,
            pinned_sha: &CommitSha,
        ) -> Self {
            Self {
                artifact_id,
                reason: format!(
                    "belongs to commit {actual_sha}, not the pinned commit {pinned_sha}"
                ),
            }
        }

        pub(super) fn artifact_id(&self) -> ArtifactId {
            self.artifact_id
        }

        pub(super) fn reason(&self) -> &str {
            &self.reason
        }
    }

    impl SelectedRevisionArtifact {
        fn new(download_location: GithubRevisionDownloadLocation, wasm_bytes: Vec<u8>) -> Self {
            Self {
                download_location,
                wasm_bytes,
                recovery: None,
            }
        }

        fn recovered_from(mut self, recovery: RevisionArtifactRecovery) -> Self {
            self.recovery = Some(recovery);
            self
        }

        pub(super) fn artifact_id(&self) -> ArtifactId {
            self.download_location.artifact_id()
        }

        pub(super) fn download_location(&self) -> &GithubRevisionDownloadLocation {
            &self.download_location
        }

        pub(super) fn wasm_bytes(&self) -> &[u8] {
            &self.wasm_bytes
        }

        pub(super) fn recovery(&self) -> Option<&RevisionArtifactRecovery> {
            self.recovery.as_ref()
        }
    }

    struct CandidateWasm {
        download_location: GithubRevisionDownloadLocation,
        artifact_name: String,
        entry: WasmZipEntry,
    }

    mod distinct_wasm_content {
        use super::*;

        pub(super) trait WasmContent {
            fn content(&self) -> &[u8];
        }

        pub(super) struct UniqueWasm<T>(T);

        impl<T> UniqueWasm<T> {
            pub(super) fn into_inner(self) -> T {
                self.0
            }
        }

        pub(super) enum UniqueWasmError<T> {
            Empty,
            Multiple(Vec<T>),
        }

        pub(super) fn unique_wasm<T: WasmContent>(
            mut entries: Vec<T>,
        ) -> Result<UniqueWasm<T>, UniqueWasmError<T>> {
            let distinct_hash_count = entries
                .iter()
                .map(|entry| <[u8; 32]>::from(Sha256::digest(entry.content())))
                .collect::<HashSet<_>>()
                .len();
            match distinct_hash_count {
                0 => Err(UniqueWasmError::Empty),
                1 => Ok(UniqueWasm(entries.remove(0))),
                _ => Err(UniqueWasmError::Multiple(entries)),
            }
        }
    }

    use distinct_wasm_content::{UniqueWasmError, WasmContent, unique_wasm};

    impl WasmContent for WasmZipEntry {
        fn content(&self) -> &[u8] {
            &self.bytes
        }
    }

    impl WasmContent for CandidateWasm {
        fn content(&self) -> &[u8] {
            &self.entry.bytes
        }
    }

    #[derive(Debug)]
    pub(super) enum LockedReplayError {
        Github {
            operation: LockedArtifactOperation,
            error: ArtifactDownloadError,
        },
        DifferentCommit(CommitSha),
        InvalidArtifact(String),
    }

    pub(super) fn select_artifact_from_runs<F, D, Z>(
        run_ids: &[WorkflowRunId],
        source: &GithubSource,
        sha: &CommitSha,
        project_dir: &ResolvedPath,
        pin_state: RevisionArtifactPinState,
        mut fetch: F,
        mut download: D,
    ) -> Result<SelectedRevisionArtifact, String>
    where
        F: FnMut(WorkflowRunId) -> Result<Vec<Artifact>, String>,
        D: FnMut(ArtifactId) -> Result<Z, ArtifactDownloadError>,
        Z: IntoRevisionArtifactDownload,
    {
        if run_ids.is_empty() {
            return Err(format!(
                "No successful workflow runs found for {source}@{sha}. Ensure CI has run successfully."
            ));
        }

        let mut candidate_names = Vec::new();
        let mut expired_names = Vec::new();
        let mut wasm_candidates = Vec::new();
        for &run_id in run_ids {
            for artifact in fetch(run_id)? {
                if artifact.expired {
                    expired_names.push(artifact.name);
                    continue;
                }
                if let Some(size_in_bytes) = artifact.size_in_bytes
                    && size_in_bytes > MAX_ARTIFACT_ZIP_COMPRESSED_SIZE
                {
                    let limit_label = byte_size_label(MAX_ARTIFACT_ZIP_COMPRESSED_SIZE);
                    return Err(format!(
                        "Candidate artifact '{}' (id {}) reports a compressed size of \
                         {size_in_bytes} bytes, which exceeds the {limit_label} limit.",
                        artifact.name, artifact.id
                    ));
                }
                candidate_names.push(artifact.name.clone());
                let download = download(artifact.id)
                    .map_err(|error| {
                        format!(
                            "Failed to download candidate artifact '{}' (id {}): {error}",
                            artifact.name, artifact.id
                        )
                    })?
                    .into_revision_artifact_download(source, artifact.id)
                    .map_err(|error| {
                        format!(
                            "Failed to validate candidate artifact '{}' (id {}) download: {error}",
                            artifact.name, artifact.id
                        )
                    })?;
                let (zip_data, download_location) = download.into_parts();
                let entries = wasm_entries(zip_data).map_err(|error| {
                    format!(
                        "Failed to inspect candidate artifact '{}' (id {}): {error}",
                        artifact.name, artifact.id
                    )
                })?;
                wasm_candidates.extend(entries.into_iter().map(|entry| CandidateWasm {
                    download_location: download_location.clone(),
                    artifact_name: artifact.name.clone(),
                    entry,
                }));
            }
        }

        match unique_wasm(wasm_candidates) {
            Ok(candidate) => {
                // Runs are supplied newest-first, so the first occurrence of
                // identical content carries the newest artifact ID.
                let candidate = candidate.into_inner();
                Ok(SelectedRevisionArtifact::new(
                    candidate.download_location,
                    candidate.entry.bytes,
                ))
            }
            Err(UniqueWasmError::Empty)
                if candidate_names.is_empty() && !expired_names.is_empty() =>
            {
                let remedy = pin_state.expired_artifact_remedy(project_dir);
                Err(format!(
                    "All artifacts in successful workflow runs for {source}@{sha} have expired: {}. \
                     Re-run CI for this commit or push a new commit (or point `revision` at one). \
                     {remedy}",
                    expired_names.join(", "),
                ))
            }
            Err(UniqueWasmError::Empty) => {
                let candidates = if candidate_names.is_empty() {
                    "(none)".to_string()
                } else {
                    candidate_names.join(", ")
                };
                let expired = if expired_names.is_empty() {
                    String::new()
                } else {
                    format!(
                        " Expired artifacts (not inspected because they expired): {}.",
                        expired_names.join(", ")
                    )
                };
                Err(format!(
                    "No .wasm entry found in any non-expired artifact for {source}@{sha}. \
                     Candidate artifacts: {candidates}.{expired}"
                ))
            }
            Err(UniqueWasmError::Multiple(wasm_candidates)) => {
                let causes = wasm_candidates
                    .iter()
                    .map(|candidate| {
                        format!("{}: {}", candidate.artifact_name, candidate.entry.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "Multiple .wasm entries found across candidate artifacts for {source}@{sha}: \
                     {causes}. Exactly one distinct .wasm content hash is required."
                ))
            }
        }
    }

    pub(super) fn select_recovery_artifact_from_runs<F, D, Z>(
        run_ids: &[WorkflowRunId],
        source: &GithubSource,
        sha: &CommitSha,
        project_dir: &ResolvedPath,
        recovery: RevisionArtifactRecovery,
        fetch: F,
        download: D,
    ) -> Result<SelectedRevisionArtifact, String>
    where
        F: FnMut(WorkflowRunId) -> Result<Vec<Artifact>, String>,
        D: FnMut(ArtifactId) -> Result<Z, ArtifactDownloadError>,
        Z: IntoRevisionArtifactDownload,
    {
        select_artifact_from_runs(
            run_ids,
            source,
            sha,
            project_dir,
            RevisionArtifactPinState::Pinned,
            fetch,
            download,
        )
        .map(|selected| selected.recovered_from(recovery))
    }

    pub(super) fn replay_locked_artifact<M, D, Z>(
        source: &GithubSource,
        sha: &CommitSha,
        artifact_id: ArtifactId,
        mut artifact_head_sha: M,
        mut download: D,
    ) -> Result<SelectedRevisionArtifact, LockedReplayError>
    where
        M: FnMut(ArtifactId) -> Result<Option<CommitSha>, ArtifactDownloadError>,
        D: FnMut(ArtifactId) -> Result<Z, ArtifactDownloadError>,
        Z: IntoRevisionArtifactDownload,
    {
        let actual_head_sha =
            artifact_head_sha(artifact_id).map_err(|error| LockedReplayError::Github {
                operation: LockedArtifactOperation::Inspect,
                error,
            })?;
        if let Some(actual_head_sha) = actual_head_sha
            && &actual_head_sha != sha
        {
            return Err(LockedReplayError::DifferentCommit(actual_head_sha));
        }
        let download = download(artifact_id)
            .map_err(|error| LockedReplayError::Github {
                operation: LockedArtifactOperation::Download,
                error,
            })?
            .into_revision_artifact_download(source, artifact_id)
            .map_err(LockedReplayError::InvalidArtifact)?;
        let (zip_data, download_location) = download.into_parts();
        let entries = wasm_entries(zip_data).map_err(|error| {
            LockedReplayError::InvalidArtifact(format!(
                "Failed to inspect locked artifact {artifact_id} for {source}@{sha}: {error}"
            ))
        })?;
        let entry = match unique_wasm(entries) {
            Ok(entry) => entry.into_inner(),
            Err(error) => {
                let (found, entries) = match error {
                    UniqueWasmError::Empty => ("none", Vec::new()),
                    UniqueWasmError::Multiple(entries) => ("multiple distinct contents", entries),
                };
                let names = entries
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let names = if names.is_empty() { "(none)" } else { &names };
                return Err(LockedReplayError::InvalidArtifact(format!(
                    "Locked artifact {artifact_id} for {source}@{sha} must contain exactly one \
                     distinct .wasm content, found {found}: {names}. The pinned artifact itself \
                     is invalid; publishing another CI run cannot change it."
                )));
            }
        };
        Ok(SelectedRevisionArtifact::new(
            download_location,
            entry.bytes,
        ))
    }
}

use revision_artifact_selection::{
    LockedReplayError, RevisionArtifactPinState, RevisionArtifactRecovery,
    SelectedRevisionArtifact, replay_locked_artifact, select_artifact_from_runs,
    select_recovery_artifact_from_runs,
};

fn locked_artifact_error(
    operation: LockedArtifactOperation,
    source: &GithubSource,
    sha: &CommitSha,
    artifact_id: ArtifactId,
    error: &ArtifactDownloadError,
) -> String {
    let verb = operation.verb();
    let mut message =
        format!("Failed to {verb} locked artifact {artifact_id} for {source}@{sha}: {error}.");
    if error.is_retryable() {
        message.push_str(" Retry after resolving the GitHub API or network failure.");
    }
    message
}

struct RevisionArtifactLocation<'a> {
    source: &'a GithubSource,
    sha: &'a CommitSha,
    project_dir: &'a ResolvedPath,
}

impl<'a> RevisionArtifactLocation<'a> {
    fn new(source: &'a GithubSource, sha: &'a CommitSha, project_dir: &'a ResolvedPath) -> Self {
        Self {
            source,
            sha,
            project_dir,
        }
    }
}

fn resolve_revision_artifact<F, A, M, D, Z>(
    artifact_pin: &ArtifactPin<'_, RevisionArtifactPin>,
    location: RevisionArtifactLocation<'_>,
    mode: LockMode,
    mut find_runs: F,
    mut fetch: A,
    mut artifact_head_sha: M,
    mut download: D,
) -> Result<SelectedRevisionArtifact, String>
where
    F: FnMut() -> Result<Vec<WorkflowRunId>, String>,
    A: FnMut(WorkflowRunId) -> Result<Vec<Artifact>, String>,
    M: FnMut(ArtifactId) -> Result<Option<CommitSha>, ArtifactDownloadError>,
    D: FnMut(ArtifactId) -> Result<Z, ArtifactDownloadError>,
    Z: IntoRevisionArtifactDownload,
{
    let RevisionArtifactLocation {
        source,
        sha,
        project_dir,
    } = location;
    let pin_state = RevisionArtifactPinState::new(artifact_pin.lock_pin().is_some(), mode);
    let mut prefetched_artifacts = HashMap::new();
    let mut fallback_run_ids = None;
    let mut recovery = None;
    if mode != LockMode::Upgrade
        && let Some((_lock_entry, pin)) = artifact_pin.lock_pin()
    {
        match replay_locked_artifact(
            source,
            sha,
            pin.artifact_id,
            &mut artifact_head_sha,
            &mut download,
        ) {
            Ok(selected) => return Ok(selected),
            Err(LockedReplayError::Github {
                operation: _,
                error,
            }) if error.is_missing_or_gone() => {
                recovery = Some(RevisionArtifactRecovery::unavailable(pin.artifact_id));
            }
            Err(LockedReplayError::DifferentCommit(actual_sha)) => {
                recovery = Some(RevisionArtifactRecovery::different_commit(
                    pin.artifact_id,
                    &actual_sha,
                    sha,
                ));
            }
            Err(LockedReplayError::Github {
                operation: LockedArtifactOperation::Inspect,
                error,
            }) => {
                return Err(locked_artifact_error(
                    LockedArtifactOperation::Inspect,
                    source,
                    sha,
                    pin.artifact_id,
                    &error,
                ));
            }
            Err(LockedReplayError::Github {
                operation: LockedArtifactOperation::Download,
                error,
            }) => {
                let run_ids = find_runs().map_err(|listing_error| {
                    format!(
                        "{} Could not check whether the artifact expired: {listing_error}",
                        locked_artifact_error(
                            LockedArtifactOperation::Download,
                            source,
                            sha,
                            pin.artifact_id,
                            &error,
                        )
                    )
                })?;
                let mut marked_expired = false;
                for &run_id in &run_ids {
                    let artifacts = fetch(run_id).map_err(|listing_error| {
                        format!(
                            "{} Could not check whether the artifact expired: {listing_error}",
                            locked_artifact_error(
                                LockedArtifactOperation::Download,
                                source,
                                sha,
                                pin.artifact_id,
                                &error,
                            )
                        )
                    })?;
                    marked_expired |= artifacts
                        .iter()
                        .any(|artifact| artifact.id == pin.artifact_id && artifact.expired);
                    prefetched_artifacts.insert(run_id, artifacts);
                }
                if !marked_expired {
                    return Err(locked_artifact_error(
                        LockedArtifactOperation::Download,
                        source,
                        sha,
                        pin.artifact_id,
                        &error,
                    ));
                }
                recovery = Some(RevisionArtifactRecovery::unavailable(pin.artifact_id));
                fallback_run_ids = Some(run_ids);
            }
            Err(LockedReplayError::InvalidArtifact(message)) => {
                return Err(message);
            }
        }
    }
    let run_ids = match fallback_run_ids {
        Some(run_ids) => run_ids,
        None => find_runs()?,
    };
    let mut fetch_artifacts = |run_id| match prefetched_artifacts.remove(&run_id) {
        Some(artifacts) => Ok(artifacts),
        None => fetch(run_id),
    };
    match recovery {
        Some(recovery) => select_recovery_artifact_from_runs(
            &run_ids,
            source,
            sha,
            project_dir,
            recovery,
            &mut fetch_artifacts,
            &mut download,
        ),
        None => select_artifact_from_runs(
            &run_ids,
            source,
            sha,
            project_dir,
            pin_state,
            &mut fetch_artifacts,
            &mut download,
        ),
    }
}

fn artifact_head_sha<H: GithubHttp + ?Sized>(
    repo: &RepoSlug,
    artifact_id: ArtifactId,
    api: &GithubApi<'_, H>,
) -> Result<Option<CommitSha>, ArtifactDownloadError> {
    api.artifact(repo, artifact_id)
        .map(|artifact| artifact.workflow_run.and_then(|run| run.head_sha))
        .map_err(ArtifactDownloadError::from_github)
}

/// Download a GitHub Actions artifact ZIP.
fn download_artifact_zip<H: GithubHttp + ?Sized>(
    repo: &RepoSlug,
    artifact_id: ArtifactId,
    api: &GithubApi<'_, H>,
) -> Result<RevisionArtifactDownload, ArtifactDownloadError> {
    api.download_artifact_zip(repo, artifact_id, MAX_ARTIFACT_ZIP_COMPRESSED_SIZE)
        .map(|downloaded| {
            let (zip_data, location) = downloaded.into_parts();
            RevisionArtifactDownload::from_fetched(zip_data, location)
        })
        .map_err(ArtifactDownloadError::from_github)
}

fn stage_selected_artifact<'lock>(
    install_lock: &'lock ProviderInstallLock,
    destination: &WasmArtifactPath,
    selected: &SelectedRevisionArtifact,
) -> Result<StagedArtifact<'lock>, String> {
    let mut staged = StagedArtifact::for_project(install_lock, destination).map_err(|error| {
        format!(
            "Failed to stage provider artifact {}: {error}",
            destination.display()
        )
    })?;
    staged
        .write_all(selected.wasm_bytes())
        .map_err(|error| format!("Failed to write selected WASM file: {error}"))?;
    Ok(staged)
}

/// Cache path for revision-based providers.
/// Uses `rev-{sha_prefix}` as the version directory.
pub fn cache_path_revision(
    base_dir: &ResolvedPath,
    source: &GithubSource,
    sha: &CommitSha,
) -> WasmArtifactPath {
    let sha_prefix = sha.short();
    let child = Path::new(".carina")
        .join("providers")
        .join(source.to_string())
        .join(format!("rev-{sha_prefix}"))
        .join(format!("{}.wasm", source.repo()));
    WasmArtifactPath::in_project_cache(base_dir, &child)
}

pub(crate) fn global_cache_path_revision(
    user_dirs: &carina_core::UserDirs,
    source: &GithubSource,
    sha: &CommitSha,
) -> Option<GlobalArtifactPath> {
    let sha_prefix = sha.short();
    global_cache_artifact_path(
        user_dirs,
        PathBuf::from(source.to_string())
            .join(format!("rev-{sha_prefix}"))
            .join(format!("{}.wasm", source.repo())),
    )
}

mod revision_artifact_cache {
    use super::*;

    #[derive(Debug)]
    pub(super) enum PublishError<E> {
        Metadata(io::Error),
        Artifact(E),
    }
    pub(super) struct CachedRevisionArtifact {
        artifact_id: ArtifactId,
        path: ResolvedPath,
    }
    impl CachedRevisionArtifact {
        pub(super) fn artifact_id(&self) -> ArtifactId {
            self.artifact_id
        }
        pub(super) fn path(&self) -> &ResolvedPath {
            &self.path
        }
    }
    fn sidecar_path(wasm_path: &ResolvedPath) -> io::Result<ResolvedPath> {
        let mut name = wasm_path
            .display()
            .file_name()
            .unwrap_or_default()
            .to_os_string();
        name.push(".artifact-id");
        wasm_path
            .parent()
            .ok_or_else(|| io::Error::other("cache artifact has no parent"))?
            .join(name)
    }
    fn read_artifact_id(wasm_path: &ResolvedPath) -> Option<ArtifactId> {
        let file = sidecar_path(wasm_path).ok()?.open_read().ok()?;
        let mut value = String::new();
        file.take(64).read_to_string(&mut value).ok()?;
        serde_json::from_str(value.trim()).ok()
    }
    pub(super) fn read(
        wasm_path: &ResolvedPath,
        fallback_artifact_id: ArtifactId,
    ) -> Option<CachedRevisionArtifact> {
        wasm_path.exists().then(|| CachedRevisionArtifact {
            artifact_id: read_artifact_id(wasm_path).unwrap_or(fallback_artifact_id),
            path: wasm_path.clone(),
        })
    }
    fn write(wasm_path: &ResolvedPath, artifact_id: ArtifactId) -> io::Result<()> {
        let sidecar = sidecar_path(wasm_path)?;
        if let Some(parent) = sidecar.parent() {
            parent.create_dir_all()?;
        }
        sidecar.atomic_replace(format!("{artifact_id}\n").as_bytes())
    }
    pub(super) fn publish<T, E>(
        wasm_path: &ResolvedPath,
        artifact_id: ArtifactId,
        publish_artifact: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, PublishError<E>> {
        write(wasm_path, artifact_id).map_err(PublishError::Metadata)?;
        publish_artifact().map_err(PublishError::Artifact)
    }
    pub(super) fn remove(wasm_path: &ResolvedPath) -> io::Result<()> {
        for path in [sidecar_path(wasm_path)?, wasm_path.clone()] {
            match path.remove() {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

use revision_artifact_cache::CachedRevisionArtifact;

mod verified_revision_artifact {
    use super::*;

    enum RevisionArtifactProvenance {
        Cached(ArtifactId),
        Downloaded(GithubRevisionDownloadLocation),
    }

    impl RevisionArtifactProvenance {
        fn artifact_id(&self) -> ArtifactId {
            match self {
                Self::Cached(artifact_id) => *artifact_id,
                Self::Downloaded(location) => location.artifact_id(),
            }
        }
    }

    pub(super) struct VerifiedRevisionArtifact {
        provenance: RevisionArtifactProvenance,
        name: String,
        content: RevisionArtifactContent,
    }

    enum RevisionArtifactContent {
        Verified(Box<VerifiedArtifact>),
        FirstUse(Box<crate::verified_artifact::PublishedArtifact>),
    }

    pub(super) enum PublishedRevisionArtifact {
        Pinned {
            artifact: VerifiedRevisionArtifact,
            pin: RevisionArtifactPin,
        },
        FirstUse(VerifiedRevisionArtifact),
    }

    impl PublishedRevisionArtifact {
        fn artifact(&self) -> &VerifiedRevisionArtifact {
            match self {
                Self::Pinned { artifact, .. } | Self::FirstUse(artifact) => artifact,
            }
        }
    }

    impl VerifiedRevisionArtifact {
        fn new(
            provenance: RevisionArtifactProvenance,
            name: &str,
            content: RevisionArtifactContent,
        ) -> Self {
            Self {
                provenance,
                name: name.to_string(),
                content,
            }
        }

        fn from_cached(artifact_id: ArtifactId, artifact: VerifiedArtifact, name: &str) -> Self {
            Self::new(
                RevisionArtifactProvenance::Cached(artifact_id),
                name,
                RevisionArtifactContent::Verified(Box::new(artifact)),
            )
        }

        fn from_downloaded(
            selected: &SelectedRevisionArtifact,
            artifact: VerifiedArtifact,
            name: &str,
        ) -> Self {
            Self::new(
                RevisionArtifactProvenance::Downloaded(selected.download_location().clone()),
                name,
                RevisionArtifactContent::Verified(Box::new(artifact)),
            )
        }

        pub(super) fn artifact_id(&self) -> ArtifactId {
            self.provenance.artifact_id()
        }

        pub(super) fn path(&self) -> &WasmArtifactPath {
            match &self.content {
                RevisionArtifactContent::Verified(artifact) => artifact.path(),
                RevisionArtifactContent::FirstUse(artifact) => artifact.path(),
            }
        }

        pub(super) fn name(&self) -> &str {
            &self.name
        }

        pub(super) fn sha256(&self) -> &str {
            match &self.content {
                RevisionArtifactContent::Verified(artifact) => artifact.sha256(),
                RevisionArtifactContent::FirstUse(artifact) => artifact.sha256(),
            }
        }

        fn source(&self) -> &RemoteSourceKey {
            match &self.content {
                RevisionArtifactContent::Verified(artifact) => artifact.source(),
                RevisionArtifactContent::FirstUse(artifact) => artifact.source(),
            }
        }

        pub(super) fn into_verified(
            self,
            source: &GithubSource,
            revision: &str,
            sha: &CommitSha,
        ) -> Result<VerifiedArtifact, String> {
            // First-use bytes need their newly produced entry for verification.
            // Existing witnesses are rebound at the common remote resolver seam.
            let entry = revision_lock_entry(source, &self, revision, sha);
            match self.content {
                RevisionArtifactContent::Verified(artifact) => Ok(*artifact),
                RevisionArtifactContent::FirstUse(artifact) => artifact.verify(&entry, &self.name),
            }
            .map_err(|error| error.to_string())
        }

        fn record_origin_download(&self, user_dirs: &UserDirs) -> Result<(), String> {
            let RevisionArtifactProvenance::Downloaded(location) = &self.provenance else {
                return Err(
                    "cached revision artifact cannot create an origin trust record".to_string(),
                );
            };
            record_verified_revision_origin_download(
                user_dirs,
                self.source(),
                location.clone(),
                self.sha256(),
            )
            .map_err(String::from)
        }
    }

    pub(super) fn from_existing<R>(
        permit: &CacheReusePermit,
        cached: &CachedRevisionArtifact,
        lock_entry: &crate::provider_resolver::LockEntry<R>,
        name: &str,
        install_lock: &ProviderInstallLock,
    ) -> Result<VerifiedRevisionArtifact, VerifiedArtifactError> {
        let artifact = VerifiedArtifact::from_cache(permit, lock_entry, name, install_lock)?;
        if install_lock
            .project_artifact(artifact.path())
            .map_err(|error| VerifiedArtifactError::Other(error.to_string()))?
            .identity()
            != cached.path().identity()
        {
            return Err(VerifiedArtifactError::Other(format!(
                "Cached revision artifact path {} does not match lock-selected path {}",
                cached.path().display(),
                artifact.path().display(),
            )));
        }
        Ok(VerifiedRevisionArtifact::from_cached(
            cached.artifact_id(),
            artifact,
            name,
        ))
    }

    pub(super) fn install_project_artifact_from_global_cache<R>(
        permit: &CacheReusePermit,
        cached: &CachedRevisionArtifact,
        install_lock: &ProviderInstallLock,
        destination: &WasmArtifactPath,
        lock_entry: &crate::provider_resolver::LockEntry<R>,
        name: &str,
    ) -> Result<VerifiedRevisionArtifact, VerifiedArtifactError> {
        let target = install_lock
            .project_artifact(destination)
            .map_err(|error| VerifiedArtifactError::Other(error.to_string()))?;
        revision_artifact_cache::publish(&target, cached.artifact_id(), || {
            crate::install_lock::install_project_artifact_from_global_cache(
                permit,
                install_lock,
                cached.path(),
                destination,
                lock_entry,
                name,
            )
            .map(|artifact| {
                VerifiedRevisionArtifact::from_cached(cached.artifact_id(), artifact, name)
            })
        })
        .map_err(|error| match error {
            revision_artifact_cache::PublishError::Metadata(error) => VerifiedArtifactError::Other(
                revision_cache_metadata_error(destination.display(), error),
            ),
            revision_artifact_cache::PublishError::Artifact(error) => error,
        })
    }

    fn from_downloaded(
        selected: &SelectedRevisionArtifact,
        downloaded: DownloadedArtifact<RevisionArtifactPin>,
        name: &str,
    ) -> PublishedRevisionArtifact {
        match downloaded {
            DownloadedArtifact::Verified { artifact, pin } => PublishedRevisionArtifact::Pinned {
                artifact: VerifiedRevisionArtifact::from_downloaded(selected, *artifact, name),
                pin,
            },
            DownloadedArtifact::FirstUse(artifact) => {
                PublishedRevisionArtifact::FirstUse(VerifiedRevisionArtifact::new(
                    RevisionArtifactProvenance::Downloaded(selected.download_location().clone()),
                    name,
                    RevisionArtifactContent::FirstUse(artifact),
                ))
            }
        }
    }

    pub(super) fn publish_download(
        user_dirs: &UserDirs,
        selected: &SelectedRevisionArtifact,
        install_lock: &ProviderInstallLock,
        destination: &WasmArtifactPath,
        pin: ArtifactPin<'_, RevisionArtifactPin>,
        name: &str,
    ) -> Result<PublishedRevisionArtifact, String> {
        let target = install_lock
            .project_artifact(destination)
            .map_err(|error| error.to_string())?;
        revision_artifact_cache::publish(&target, selected.artifact_id(), || {
            let staged = stage_selected_artifact(install_lock, destination, selected)?;
            let downloaded = crate::verified_artifact::publish_revision_download(staged, pin)?;
            let published = from_downloaded(selected, downloaded, name);
            published.artifact().record_origin_download(user_dirs)?;
            Ok(published)
        })
        .map_err(|error| match error {
            revision_artifact_cache::PublishError::Metadata(error) => {
                revision_cache_metadata_error(destination.display(), error)
            }
            revision_artifact_cache::PublishError::Artifact(error) => error,
        })
    }
}

use verified_revision_artifact::{PublishedRevisionArtifact, VerifiedRevisionArtifact};

fn revision_lock_entry(
    source: &GithubSource,
    artifact: &VerifiedRevisionArtifact,
    revision: &str,
    resolved_sha: &CommitSha,
) -> crate::provider_resolver::LockEntry {
    crate::provider_resolver::LockEntry {
        name: artifact.name().to_string(),
        kind: crate::provider_resolver::LockEntryKind::Revision {
            source: source.clone(),
            revision: revision.to_string(),
            resolved_sha: resolved_sha.clone(),
            artifact_id: artifact.artifact_id(),
        },
        sha256: artifact.sha256().to_string(),
        registry: None,
    }
}

fn revision_cache_metadata_error(
    wasm_path: &carina_core::paths::DisplayPath,
    error: io::Error,
) -> String {
    format!(
        "Failed to write revision cache metadata {}: {error}",
        wasm_path
    )
}

fn install_global_revision_artifact(
    source: &ResolvedPath,
    destination: &GlobalArtifactPath,
    artifact_id: ArtifactId,
) -> Result<(), String> {
    let target = ResolvedPath::new(destination.as_path()).map_err(|error| error.to_string())?;
    revision_artifact_cache::publish(&target, artifact_id, || {
        install_global_artifact_atomically(source, destination)
    })
    .map_err(|error| match error {
        revision_artifact_cache::PublishError::Metadata(error) => {
            revision_cache_metadata_error(destination.display(), error)
        }
        revision_artifact_cache::PublishError::Artifact(error) => {
            let cleanup = revision_artifact_cache::remove(&target);
            match cleanup {
                Ok(()) => format!(
                    "Failed to install global revision cache artifact {}: {error}. The incomplete cache entry was removed.",
                    destination.display()
                ),
                Err(cleanup_error) => format!(
                    "Failed to install global revision cache artifact {}: {error}. Failed to remove the incomplete cache entry: {cleanup_error}.",
                    destination.display()
                ),
            }
        }
    })
}

fn revision_artifact_recovery_notice(
    recovery: &RevisionArtifactRecovery,
    replacement_artifact_id: ArtifactId,
    mode: LockMode,
    project_dir: &Path,
) -> Option<String> {
    if recovery.artifact_id() == replacement_artifact_id {
        return None;
    }
    let lock_status = match mode {
        LockMode::Locked => format!(
            "Running `{}` updates the lock.",
            ProjectCommand::new("init", project_dir)
        ),
        LockMode::Normal | LockMode::Upgrade => "The lock was updated.".to_string(),
    };
    Some(format!(
        "Pinned artifact {} {}; the artifact with the same sha256 was re-selected \
         ({replacement_artifact_id}). {lock_status}",
        recovery.artifact_id(),
        recovery.reason(),
    ))
}

struct RevisionGithubOps<R, F, A, M, D> {
    resolve_ref: R,
    list_runs: F,
    list_artifacts: A,
    artifact_head_sha: M,
    download_artifact: D,
}

/// Resolve a provider by revision: download from CI artifacts if not cached.
pub fn resolve_provider_by_revision(
    user_dirs: &UserDirs,
    lock_file: &mut GuardedLockFile<'_>,
    source: &GithubSource,
    revision: &str,
    name: &str,
    mode: LockMode,
) -> Result<(WasmArtifactPath, CommitSha), String> {
    let token = get_github_token()?;
    let http = UreqGithubHttp::default();
    let api = GithubApi::new(&http, Some(&token));
    resolve_provider_by_revision_with_api(user_dirs, lock_file, source, revision, name, mode, &api)
        .map(|(artifact, sha)| (artifact.path().clone(), sha))
}

pub(crate) fn resolve_provider_by_revision_with_api<H: GithubHttp + ?Sized>(
    user_dirs: &UserDirs,
    lock_file: &mut GuardedLockFile<'_>,
    source: &GithubSource,
    revision: &str,
    name: &str,
    mode: LockMode,
    api: &GithubApi<'_, H>,
) -> Result<(VerifiedArtifact, CommitSha), String> {
    let (repo, git_ref) = validate_revision_location(source, revision)?;
    resolve_provider_by_revision_with(
        user_dirs,
        lock_file,
        source,
        revision,
        name,
        mode,
        RevisionGithubOps {
            resolve_ref: || resolve_typed_ref_to_sha(source, revision, &repo, &git_ref, api),
            list_runs: |sha: CommitSha| find_workflow_run_ids(source, &repo, &sha, api),
            list_artifacts: |run_id| fetch_run_artifacts(&repo, run_id, api),
            artifact_head_sha: |artifact_id| artifact_head_sha(&repo, artifact_id, api),
            download_artifact: |artifact_id| download_artifact_zip(&repo, artifact_id, api),
        },
    )
}

fn resolve_provider_by_revision_with<R, F, A, M, D, Z>(
    user_dirs: &UserDirs,
    lock_file: &mut GuardedLockFile<'_>,
    source: &GithubSource,
    revision: &str,
    name: &str,
    mode: LockMode,
    github: RevisionGithubOps<R, F, A, M, D>,
) -> Result<(VerifiedArtifact, CommitSha), String>
where
    R: FnMut() -> Result<CommitSha, String>,
    F: FnMut(CommitSha) -> Result<Vec<WorkflowRunId>, String>,
    A: FnMut(WorkflowRunId) -> Result<Vec<Artifact>, String>,
    M: FnMut(ArtifactId) -> Result<Option<CommitSha>, ArtifactDownloadError>,
    D: FnMut(ArtifactId) -> Result<Z, ArtifactDownloadError>,
    Z: IntoRevisionArtifactDownload,
{
    let RevisionGithubOps {
        mut resolve_ref,
        mut list_runs,
        mut list_artifacts,
        mut artifact_head_sha,
        mut download_artifact,
    } = github;
    let install_lock = lock_file.install_lock();
    let base_dir = install_lock.project_dir();
    let source_key = source.source_key();

    // 1. Resolve revision to SHA
    let sha = if mode != LockMode::Upgrade
        && let Some(lock_entry) = lock_file.find_by_source_key(&source_key)
        && let super::provider_resolver::LockEntryKind::Revision {
            source: _,
            revision: locked_revision,
            resolved_sha,
            artifact_id: _,
        } = &lock_entry.kind
        && locked_revision == revision
    {
        // Reuse locked SHA if revision matches (skip on upgrade)
        resolved_sha.clone()
    } else {
        eprintln!(
            "Resolving revision '{}' for provider '{}'...",
            revision, name
        );
        resolve_ref()?
    };

    let artifact_pin = lookup_revision_artifact_pin(lock_file, &source_key, revision, &sha, name);
    if mode == LockMode::Locked && artifact_pin.lock_pin().is_none() {
        return Err(format!(
            "Locked resolution for provider '{name}' has no matching revision entry"
        ));
    }

    // As in version mode, machine-local artifacts are never first-use trust
    // anchors. Reuse requires this exact revision pin and cache permission;
    // every remote source needs a user-owned trust record for the same bytes.
    let wasm_path = cache_path_revision(base_dir, source, &sha);
    if mode != LockMode::Upgrade
        && let Some((lock_entry, pin)) = artifact_pin.lock_pin()
        && let Some(permit) = artifact_pin.cache_reuse_permit(user_dirs)
        && let Some(cached) = install_lock
            .project_artifact(&wasm_path)
            .ok()
            .and_then(|path| revision_artifact_cache::read(&path, pin.artifact_id))
    {
        let pin = pin.clone();
        let verified = match verified_revision_artifact::from_existing(
            &permit,
            &cached,
            lock_entry,
            name,
            install_lock,
        ) {
            Ok(verified) => verified,
            Err(VerifiedArtifactError::ChecksumMismatch(mismatch)) => {
                let removal = install_lock
                    .project_artifact(&wasm_path)
                    .and_then(|path| revision_artifact_cache::remove(&path));
                return Err((*mismatch).after_cache_removal(wasm_path.display(), removal));
            }
            Err(VerifiedArtifactError::Other(message)) => return Err(message),
        };
        if mode != LockMode::Locked {
            lock_file.upsert(revision_lock_entry(
                source,
                &verified,
                &pin.revision,
                &pin.resolved_sha,
            ));
        }
        return Ok((verified.into_verified(source, revision, &sha)?, sha));
    }

    if mode != LockMode::Upgrade
        && let Some((lock_entry, pin)) = artifact_pin.lock_pin()
        && let Some(permit) = artifact_pin.cache_reuse_permit(user_dirs)
        && let Some(global_wasm) = global_cache_path_revision(user_dirs, source, &sha)
        && let Some(cached) = ResolvedPath::new(global_wasm.as_path())
            .ok()
            .and_then(|path| revision_artifact_cache::read(&path, pin.artifact_id))
    {
        let pin = pin.clone();
        let verified = match verified_revision_artifact::install_project_artifact_from_global_cache(
            &permit,
            &cached,
            install_lock,
            &wasm_path,
            lock_entry,
            name,
        ) {
            Ok(verified) => verified,
            Err(VerifiedArtifactError::ChecksumMismatch(mismatch)) => {
                let removal = ResolvedPath::new(global_wasm.as_path())
                    .and_then(|path| revision_artifact_cache::remove(&path));
                return Err((*mismatch).after_cache_removal(global_wasm.display(), removal));
            }
            Err(VerifiedArtifactError::Other(message)) => return Err(message),
        };
        if mode != LockMode::Locked {
            lock_file.upsert(revision_lock_entry(
                source,
                &verified,
                &pin.revision,
                &pin.resolved_sha,
            ));
        }
        eprintln!(
            "Installed provider '{}' from global cache ({}@{})",
            name,
            source,
            sha.short()
        );
        return Ok((verified.into_verified(source, revision, &sha)?, sha));
    }

    // 3. Download from CI artifacts
    eprintln!(
        "Downloading provider '{}' from CI artifacts ({source}@{})...",
        name,
        sha.short()
    );

    let selected = resolve_revision_artifact(
        &artifact_pin,
        RevisionArtifactLocation::new(source, &sha, base_dir),
        mode,
        || list_runs(sha.clone()),
        &mut list_artifacts,
        &mut artifact_head_sha,
        &mut download_artifact,
    )?;
    let published = verified_revision_artifact::publish_download(
        user_dirs,
        &selected,
        install_lock,
        &wasm_path,
        artifact_pin,
        name,
    )?;
    let verified = match published {
        PublishedRevisionArtifact::Pinned { artifact, pin } => {
            if mode != LockMode::Locked {
                lock_file.upsert(revision_lock_entry(
                    source,
                    &artifact,
                    &pin.revision,
                    &pin.resolved_sha,
                ));
            }
            artifact
        }
        PublishedRevisionArtifact::FirstUse(artifact) => {
            if mode == LockMode::Locked {
                return Err(format!(
                    "Locked resolution for provider '{name}' has no matching revision entry"
                ));
            }
            lock_file.upsert(revision_lock_entry(source, &artifact, revision, &sha));
            artifact
        }
    };
    let installed_path = verified.path().clone();

    // Save to global cache
    if let Some(global_wasm) = global_cache_path_revision(user_dirs, source, &sha) {
        install_global_revision_artifact(
            &install_lock
                .project_artifact(&installed_path)
                .map_err(|error| error.to_string())?,
            &global_wasm,
            verified.artifact_id(),
        )?;
    }

    if let Some(recovery) = selected.recovery()
        && let Some(notice) = revision_artifact_recovery_notice(
            recovery,
            selected.artifact_id(),
            mode,
            &base_dir.source_label(),
        )
    {
        eprintln!("{notice}");
    }

    eprintln!("Installed provider '{}' ({source}@{})", name, sha.short());

    Ok((verified.into_verified(source, revision, &sha)?, sha))
}

#[cfg(test)]
mod tests {
    fn test_github_source(value: &str) -> carina_core::provider_source::GithubSource {
        use carina_core::provider_source::{ProviderSource, RemoteSource};
        let ProviderSource::Remote(RemoteSource::GithubDirect(source)) = value.parse().unwrap()
        else {
            panic!("expected github source: {value}");
        };
        source
    }

    use super::*;
    use crate::github::{FixtureGithubHttp, GithubRequest};
    use crate::provider_resolver::{LockEntry, RegistryLock, sha256_file};
    use carina_core::provider_source::{ProviderSource, RemoteSource};
    use sha2::{Digest, Sha256};
    use std::cell::{Cell, RefCell};

    fn github_source(owner: &str, repo: &str) -> GithubSource {
        match format!("github.com/{owner}/{repo}")
            .parse::<ProviderSource>()
            .unwrap()
        {
            ProviderSource::Remote(RemoteSource::GithubDirect(source)) => source,
            source => panic!("expected GitHub source: {source}"),
        }
    }

    fn commit_sha(value: &str) -> CommitSha {
        CommitSha::new(value.to_string()).expect("test commit SHA must be canonical")
    }

    fn test_sha() -> CommitSha {
        commit_sha(TEST_SHA)
    }

    fn test_artifact_id(value: u64) -> ArtifactId {
        ArtifactId::from_lock(value)
    }

    fn revision_sidecar_path(wasm_path: &Path) -> PathBuf {
        let mut sidecar = wasm_path.as_os_str().to_os_string();
        sidecar.push(".artifact-id");
        PathBuf::from(sidecar)
    }

    fn write_revision_cache_metadata_for_test(wasm_path: &Path, artifact_id: ArtifactId) {
        revision_artifact_cache::publish(
            &carina_core::paths::ResolvedPath::new(wasm_path).unwrap(),
            artifact_id,
            || Ok::<(), io::Error>(()),
        )
        .unwrap();
    }

    fn trust_record_files(root: &Path) -> Vec<PathBuf> {
        fn visit(current: &Path, files: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(current).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, files);
                } else {
                    files.push(path);
                }
            }
        }

        let mut files = Vec::new();
        visit(root, &mut files);
        files.sort();
        files
    }

    fn record_revision_lock_trust(
        user_dirs: &UserDirs,
        lock_file: &crate::provider_resolver::LockFile,
        source: &GithubSource,
        sha: &CommitSha,
    ) {
        let entry = lock_file
            .find_by_source_key_and_sha(&source.source_key(), sha)
            .expect("test revision lock entry");
        let artifact_id = match &entry.kind {
            crate::provider_resolver::LockEntryKind::Revision { artifact_id, .. } => *artifact_id,
            kind => panic!("expected revision lock entry, got {kind:?}"),
        };
        crate::verified_artifact::record_verified_revision_origin_download(
            user_dirs,
            &source.source_key(),
            GithubRevisionDownloadLocation::new(RepoSlug::try_from(source).unwrap(), artifact_id),
            &entry.sha256,
        )
        .unwrap();
    }

    fn workflow_run_id(value: u64) -> WorkflowRunId {
        serde_json::from_value(serde_json::json!(value)).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn revision_cache_symlink_retarget_reads_pinned_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let replacement = temp.path().join("replacement");
        let alias = temp.path().join("alias");
        for (directory, id) in [(&original, 7), (&replacement, 9)] {
            std::fs::create_dir(directory).unwrap();
            std::fs::write(directory.join("provider.wasm"), b"provider").unwrap();
            std::fs::write(
                directory.join("provider.wasm.artifact-id"),
                format!("{id}\n"),
            )
            .unwrap();
        }
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let root = ResolvedPath::new(&alias).unwrap();
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&replacement, &alias).unwrap();
        let cached = revision_artifact_cache::read(
            &root.join("provider.wasm").unwrap(),
            test_artifact_id(1),
        )
        .unwrap();
        assert_eq!(cached.artifact_id(), test_artifact_id(7));
        assert_eq!(
            root.join("provider.wasm").unwrap().read().unwrap(),
            b"provider"
        );
    }

    #[test]
    fn invalid_config_revision_is_rejected_before_any_github_request() {
        let source = github_source("carina-rs", "provider");
        let http = FixtureGithubHttp::default();
        let api = GithubApi::new(&http, Some("token"));

        for revision in ["%2e%2e", "..", "/", "?", "#", "%2F", " ", ""] {
            let error = resolve_ref_to_sha_with_api(&source, revision, &api).unwrap_err();
            assert!(
                error.contains("invalid GitHub git ref"),
                "{revision}: {error}"
            );
        }
        assert!(http.requests().is_empty());
    }

    #[test]
    fn test_cache_path_revision() {
        let base = Path::new("/tmp/project");
        let sha = commit_sha("abc123def456789012345678901234567890abcd");
        let source = github_source("carina-rs", "carina-provider-awscc");
        let path = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(base).unwrap(),
            &source,
            &sha,
        );
        assert_eq!(
            path.as_path(),
            PathBuf::from(
                "/tmp/project/.carina/providers/github.com/carina-rs/carina-provider-awscc/rev-abc123def456/carina-provider-awscc.wasm"
            )
        );
    }

    #[test]
    fn commit_sha_short_returns_twelve_character_prefix() {
        assert_eq!(test_sha().short(), "abcdef012345");
    }

    #[test]
    fn checksum_mismatch_hint_uses_lock_derived_path_and_project_dir() {
        let user_dirs = carina_core::TestUserDirs::new();
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("infra/foo");
        let source = test_source();
        let artifact_path = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(&project_dir).unwrap(),
            &source,
            &test_sha(),
        );
        std::fs::create_dir_all(artifact_path.parent().unwrap()).unwrap();
        std::fs::write(&artifact_path, b"actual").unwrap();
        let lock_entry: LockEntry<RegistryLock> = LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: "00".repeat(32),
            registry: None::<RegistryLock>,
        };
        crate::verified_artifact::record_test_github_origin_download(
            &user_dirs,
            &source.source_key(),
            &lock_entry.sha256,
            None,
        )
        .unwrap();
        let permit =
            CacheReusePermit::check(&user_dirs, &lock_entry.sha256, &source.source_key()).unwrap();
        let nested = VerifiedArtifact::from_cache(
            &permit,
            &lock_entry,
            "aws",
            &ProviderInstallLock::acquire(
                &carina_core::paths::ResolvedPath::new(&project_dir).unwrap(),
            )
            .unwrap(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            nested.contains(&format!(
                "Run `carina init {}` to discard the mismatched copy, then run it again to download a verified one.",
                project_dir.display()
            )),
            "{nested}"
        );
    }

    #[test]
    fn cached_revision_checksum_mismatch_uses_resolver_project_dir() {
        let user_dirs = carina_core::TestUserDirs::new();
        let _env_guard = crate::test_env_guard();
        let _token = crate::ScopedEnvVar::set("GITHUB_TOKEN", "test-token");

        let dir = tempfile::tempdir().unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = test_source();
        let expected_sha256 = "0".repeat(64);
        crate::verified_artifact::record_test_github_origin_download(
            &user_dirs,
            &source.source_key(),
            &expected_sha256,
            None,
        )
        .unwrap();
        let wasm_path = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
            &source,
            &test_sha(),
        );
        std::fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        std::fs::write(&wasm_path, b"tampered provider").unwrap();
        write_revision_cache_metadata_for_test(&wasm_path, test_artifact_id(42));
        let sidecar_path = revision_sidecar_path(&wasm_path);
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(crate::provider_resolver::LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: expected_sha256,
            registry: None,
        });

        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(dir.path()).unwrap(),
        )
        .unwrap();
        let mut lock_file = install_lock.guard_lock_file_for_test(lock_file);
        let result = resolve_provider_by_revision(
            &user_dirs,
            &mut lock_file,
            &source,
            "main",
            "aws",
            LockMode::Normal,
        );
        let error = result.expect_err("the cached artifact hash must not match its lock pin");

        assert!(
            error.contains(&format!(
                "The mismatched cached copy was removed; re-run `carina init {}` to download it again.",
                dir.path().display()
            )),
            "{error}"
        );
        assert!(
            !wasm_path.exists(),
            "the mismatched project artifact must be removed before returning"
        );
        assert!(
            !sidecar_path.exists(),
            "the mismatched project's artifact-id sidecar must be removed too"
        );
    }

    #[test]
    fn fresh_revision_download_mismatch_is_rejected_before_publish() {
        let project = tempfile::tempdir().unwrap();
        let source = test_source();
        let destination = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut staged = StagedArtifact::for_project(&install_lock, &destination).unwrap();
        staged
            .write_all(b"unexpected revision origin bytes")
            .unwrap();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: "locked-revision-sha256".into(),
            registry: None,
        });
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &source.source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let error = publish_revision_download(staged, pin)
            .expect_err("fresh revision bytes must match an existing lock pin");

        assert!(error.contains("Downloaded provider 'aws'"), "{error}");
        assert!(
            error.contains("The artifact for an unchanged commit changed after it was pinned."),
            "{error}"
        );
        let project_dir = carina_core::paths::ResolvedPath::new(project.path()).unwrap();
        assert!(
            error.ends_with(&revision_artifact_replacement_remedy(project_dir.display())),
            "{error}"
        );
        assert!(!destination.as_path().exists());
    }

    #[test]
    fn revision_global_cache_mismatch_is_not_published_or_repinned() {
        let user_dirs = carina_core::TestUserDirs::new();
        let _env_guard = crate::test_env_guard();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let _token = crate::ScopedEnvVar::set("GITHUB_TOKEN", "test-token");
        let source = test_source();
        let locked_bytes = b"locked revision provider";
        let cached_bytes = b"tampered global revision provider";
        let expected_file = project.path().join("expected.wasm");
        std::fs::write(&expected_file, locked_bytes).unwrap();
        let expected_sha256 =
            sha256_file(&carina_core::paths::ResolvedPath::new(&expected_file).unwrap()).unwrap();
        crate::verified_artifact::record_test_github_origin_download(
            &user_dirs,
            &source.source_key(),
            &expected_sha256,
            None,
        )
        .unwrap();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(crate::provider_resolver::LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: expected_sha256.clone(),
            registry: None,
        });
        let lock_path = crate::provider_resolver::provider_lock_path(project.path());
        lock_file.save(&lock_path).unwrap();
        let lock_before = std::fs::read(&lock_path).unwrap();
        let global_wasm = global_cache_path_revision(&user_dirs, &source, &test_sha()).unwrap();
        std::fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        std::fs::write(global_wasm.as_path(), cached_bytes).unwrap();
        write_revision_cache_metadata_for_test(global_wasm.as_path(), test_artifact_id(42));
        let global_sidecar = revision_sidecar_path(global_wasm.as_path());
        let project_wasm = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        let actual_sha256 =
            sha256_file(&carina_core::paths::ResolvedPath::new(global_wasm.as_path()).unwrap())
                .unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let result = resolve_provider_by_revision(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
        );

        let error = result.expect_err("a global cache entry must match the revision lock pin");
        assert!(
            error.contains("SHA256 mismatch for provider 'aws'"),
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
        assert!(
            !global_sidecar.exists(),
            "a mismatched global cache entry's sidecar must be removed too"
        );
        assert_eq!(std::fs::read(&lock_path).unwrap(), lock_before);
        assert_eq!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap()
                .sha256,
            expected_sha256
        );
    }

    #[test]
    fn revision_global_cache_match_installs_without_repinning() {
        let user_dirs = carina_core::TestUserDirs::new();
        let _env_guard = crate::test_env_guard();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let _token = crate::ScopedEnvVar::set("GITHUB_TOKEN", "test-token");
        let source = test_source();
        let cached_bytes = b"lock-matching global revision provider";
        let global_wasm = global_cache_path_revision(&user_dirs, &source, &test_sha()).unwrap();
        std::fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        std::fs::write(global_wasm.as_path(), cached_bytes).unwrap();
        write_revision_cache_metadata_for_test(global_wasm.as_path(), test_artifact_id(42));
        let sha256 =
            sha256_file(&carina_core::paths::ResolvedPath::new(global_wasm.as_path()).unwrap())
                .unwrap();
        crate::verified_artifact::record_test_github_origin_download(
            &user_dirs,
            &source.source_key(),
            &sha256,
            None,
        )
        .unwrap();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(crate::provider_resolver::LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256.clone(),
            registry: None,
        });
        let lock_path = crate::provider_resolver::provider_lock_path(project.path());
        lock_file.save(&lock_path).unwrap();
        let lock_before = std::fs::read(&lock_path).unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let (resolved, resolved_sha) = resolve_provider_by_revision(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
        )
        .unwrap();

        assert_eq!(resolved_sha, test_sha());
        assert_eq!(std::fs::read(resolved.as_path()).unwrap(), cached_bytes);
        assert_eq!(
            std::fs::read_to_string(revision_sidecar_path(resolved.as_path()))
                .unwrap()
                .trim(),
            "42"
        );
        assert_eq!(std::fs::read(&lock_path).unwrap(), lock_before);
        assert_eq!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap()
                .sha256,
            sha256
        );
    }

    #[test]
    fn revision_global_sidecar_write_failure_does_not_replace_cached_bytes() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let global_wasm = global_cache_path_revision(&user_dirs, &source, &test_sha()).unwrap();
        std::fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        let old_bytes = b"old globally cached provider";
        let new_bytes = b"newly selected provider";
        std::fs::write(global_wasm.as_path(), old_bytes).unwrap();

        let sidecar = revision_sidecar_path(global_wasm.as_path());
        std::fs::create_dir(&sidecar).unwrap();

        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded =
            install_lock.guard_lock_file_for_test(crate::provider_resolver::LockFile::default());
        let result = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            RevisionGithubOps {
                resolve_ref: || Ok(test_sha()),
                list_runs: |_: CommitSha| Ok(vec![workflow_run_id(7)]),
                list_artifacts: |_| Ok(vec![artifact("provider-build", 42, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |_| Ok(artifact_zip(&[("provider.wasm", new_bytes)])),
            },
        );

        assert!(
            result.is_err(),
            "a global revision sidecar failure must be reported"
        );
        assert_eq!(
            std::fs::read(global_wasm.as_path()).unwrap(),
            old_bytes,
            "new bytes must not be installed after their sidecar write fails"
        );
    }

    #[test]
    fn revision_project_sidecar_write_failure_after_recovery_does_not_publish_bytes() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let wasm_path = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        let sidecar = revision_sidecar_path(&wasm_path);
        std::fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        std::fs::create_dir(&sidecar).unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let error = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            RevisionGithubOps {
                resolve_ref: || panic!("the locked revision SHA must be reused"),
                list_runs: |_: CommitSha| Ok(vec![workflow_run_id(7)]),
                list_artifacts: |_| Ok(vec![artifact("replacement-build", 99, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |artifact_id: ArtifactId| match artifact_id.get() {
                    42 => Err(ArtifactDownloadError::missing_or_gone(404)),
                    99 => Ok(artifact_zip(&[("provider.wasm", wasm)])),
                    other => panic!("unexpected artifact {other}"),
                },
            },
        )
        .expect_err("the project revision sidecar failure must be reported");

        assert!(error.contains("revision cache metadata"), "{error}");
        assert!(
            !wasm_path.exists(),
            "replacement bytes must not be published with stale cache metadata"
        );
        assert!(matches!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap()
                .kind,
            crate::provider_resolver::LockEntryKind::Revision { artifact_id, .. }
                if artifact_id.get() == 42
        ));
    }

    #[test]
    fn revision_cache_crash_state_is_reverified_before_use() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let wasm_path = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        std::fs::create_dir_all(wasm_path.parent().unwrap()).unwrap();
        std::fs::write(&wasm_path, b"bytes left by the previous cache entry").unwrap();
        let publish_error = revision_artifact_cache::publish(
            &carina_core::paths::ResolvedPath::new(&wasm_path).unwrap(),
            test_artifact_id(99),
            || -> Result<(), io::Error> {
                Err(io::Error::other("simulated byte publication failure"))
            },
        )
        .unwrap_err();
        assert!(matches!(
            publish_error,
            revision_artifact_cache::PublishError::Artifact(_)
        ));
        let sidecar = revision_sidecar_path(&wasm_path);
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap().trim(), "99");
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"locked provider"),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let error = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            RevisionGithubOps {
                resolve_ref: || panic!("the locked revision SHA must be reused"),
                list_runs: |_| panic!("an invalid warm cache must fail before origin recovery"),
                list_artifacts: |_| panic!("an invalid warm cache must not list artifacts"),
                artifact_head_sha: |_| panic!("an invalid warm cache must not inspect metadata"),
                download_artifact: |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                    panic!("an invalid warm cache must not download")
                },
            },
        )
        .expect_err("the old bytes must still be checked against the sha256 pin");

        assert!(error.contains("SHA256 mismatch"), "{error}");
        assert!(!wasm_path.exists());
        assert!(!sidecar.exists());
    }

    #[test]
    fn test_get_github_token_from_env() {
        // This test only verifies the env var path; gh CLI path is harder to unit test
        let _env_guard = crate::test_env_guard();
        let _token = crate::ScopedEnvVar::set("GITHUB_TOKEN", "test-token-123");
        let token = get_github_token().unwrap();
        assert_eq!(token, "test-token-123");
    }

    #[test]
    fn github_round1_missing_gh_failure_is_informative_without_stderr_or_tokens() {
        let _env_guard = crate::test_env_guard();
        let directory = tempfile::tempdir().unwrap();
        let _token = crate::ScopedEnvVar::set("GITHUB_TOKEN", "");
        let _path = crate::ScopedEnvVar::set("PATH", directory.path().to_str().unwrap());
        let error = get_github_token().unwrap_err();
        assert!(
            error.contains("gh auth token --hostname github.com"),
            "{error}"
        );
        assert!(
            error.contains("GITHUB_TOKEN") && error.contains("gh auth login"),
            "{error}"
        );
    }

    const TEST_SOURCE: &str = "github.com/carina-rs/carina-provider-aws";
    const TEST_SHA: &str = "abcdef0123456789abcdef0123456789abcdef01";
    const OTHER_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn test_source() -> GithubSource {
        github_source("carina-rs", "carina-provider-aws")
    }

    fn artifact(name: &str, id: u64, expired: bool) -> Artifact {
        Artifact {
            id: ArtifactId::from_lock(id),
            name: name.to_string(),
            expired,
            size_in_bytes: None,
        }
    }

    fn workflow_run(
        id: u64,
        event: Option<&str>,
        head_repository: Option<&str>,
        head_sha: Option<&str>,
    ) -> GithubWorkflowRunResponse {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "event": event,
            "head_repository": head_repository.map(|full_name| serde_json::json!({
                "full_name": full_name,
            })),
            "head_sha": head_sha,
        }))
        .unwrap()
    }

    #[test]
    fn revision_workflow_run_filter_rejects_fork_pull_request_run() {
        let selection = filter_workflow_runs(
            &test_source(),
            &test_sha(),
            vec![workflow_run(
                101,
                Some("pull_request"),
                Some("contributor/carina-provider-aws"),
                Some(TEST_SHA),
            )],
        );

        assert!(selection.eligible_run_ids.is_empty());
        assert_eq!(selection.rejected_runs.len(), 1);
        assert_eq!(selection.rejected_runs[0].run_id.get(), 101);
        assert_eq!(
            selection.rejected_runs[0].reason,
            WorkflowRunRejectionReason::EventIsNotPush
        );
    }

    #[test]
    fn revision_workflow_run_filter_rejects_same_repo_pull_request_run() {
        let selection = filter_workflow_runs(
            &test_source(),
            &test_sha(),
            vec![workflow_run(
                102,
                Some("pull_request"),
                Some("carina-rs/carina-provider-aws"),
                Some(TEST_SHA),
            )],
        );

        assert!(selection.eligible_run_ids.is_empty());
        assert_eq!(selection.rejected_runs.len(), 1);
        assert_eq!(
            selection.rejected_runs[0].reason,
            WorkflowRunRejectionReason::EventIsNotPush
        );
    }

    #[test]
    fn revision_workflow_run_filter_accepts_matching_repository_push_run_case_insensitively() {
        let selection = filter_workflow_runs(
            &test_source(),
            &test_sha(),
            vec![workflow_run(
                103,
                Some("push"),
                Some("CARINA-RS/CARINA-PROVIDER-AWS"),
                Some(TEST_SHA),
            )],
        );

        assert_eq!(
            selection
                .eligible_run_ids
                .iter()
                .map(|run_id| run_id.get())
                .collect::<Vec<_>>(),
            vec![103]
        );
        assert!(selection.rejected_runs.is_empty());
    }

    #[test]
    fn revision_workflow_run_filter_rejects_other_repository_push_run() {
        let selection = filter_workflow_runs(
            &test_source(),
            &test_sha(),
            vec![workflow_run(
                104,
                Some("push"),
                Some("carina-rs/carina-provider-aws-fork"),
                Some(TEST_SHA),
            )],
        );

        assert!(selection.eligible_run_ids.is_empty());
        assert_eq!(selection.rejected_runs.len(), 1);
        assert_eq!(
            selection.rejected_runs[0].reason,
            WorkflowRunRejectionReason::HeadRepositoryMismatch
        );
    }

    #[test]
    fn revision_workflow_run_filter_rejects_different_head_sha() {
        let selection = filter_workflow_runs(
            &test_source(),
            &test_sha(),
            vec![workflow_run(
                105,
                Some("push"),
                Some("carina-rs/carina-provider-aws"),
                Some(OTHER_SHA),
            )],
        );

        assert!(selection.eligible_run_ids.is_empty());
        assert_eq!(selection.rejected_runs.len(), 1);
        assert_eq!(
            selection.rejected_runs[0].reason,
            WorkflowRunRejectionReason::HeadShaMismatch
        );
    }

    #[test]
    fn revision_workflow_run_filter_rejects_missing_head_sha() {
        let selection = filter_workflow_runs(
            &test_source(),
            &test_sha(),
            vec![workflow_run(
                106,
                Some("push"),
                Some("carina-rs/carina-provider-aws"),
                None,
            )],
        );

        assert!(selection.eligible_run_ids.is_empty());
        assert_eq!(selection.rejected_runs.len(), 1);
        assert_eq!(
            selection.rejected_runs[0].reason,
            WorkflowRunRejectionReason::MissingHeadSha
        );
    }

    #[test]
    fn revision_workflow_run_filter_mixed_runs_keeps_only_matching_run() {
        let selection = filter_workflow_runs(
            &test_source(),
            &test_sha(),
            vec![
                workflow_run(
                    107,
                    Some("pull_request"),
                    Some("contributor/carina-provider-aws"),
                    Some(TEST_SHA),
                ),
                workflow_run(
                    108,
                    Some("pull_request"),
                    Some("carina-rs/carina-provider-aws"),
                    Some(TEST_SHA),
                ),
                workflow_run(
                    109,
                    Some("push"),
                    Some("carina-rs/carina-provider-aws"),
                    Some(TEST_SHA),
                ),
                workflow_run(
                    110,
                    Some("push"),
                    Some("other/carina-provider-aws"),
                    Some(TEST_SHA),
                ),
                workflow_run(
                    111,
                    Some("push"),
                    Some("carina-rs/carina-provider-aws"),
                    Some(OTHER_SHA),
                ),
                workflow_run(
                    112,
                    Some("push"),
                    Some("carina-rs/carina-provider-aws"),
                    None,
                ),
            ],
        );

        assert_eq!(
            selection
                .eligible_run_ids
                .iter()
                .map(|run_id| run_id.get())
                .collect::<Vec<_>>(),
            vec![109]
        );
        assert_eq!(
            selection
                .rejected_runs
                .iter()
                .map(|rejection| rejection.run_id.get())
                .collect::<Vec<_>>(),
            vec![107, 108, 110, 111, 112]
        );
    }

    #[test]
    fn revision_workflow_run_filter_no_eligible_run_error_lists_rejections() {
        let source = test_source();
        let response: GithubWorkflowRunsResponse = serde_json::from_str(
            r#"{
                "workflow_runs": [
                    {
                        "id": 109,
                        "event": "pull_request",
                        "head_sha": "abcdef0123456789abcdef0123456789abcdef01",
                        "head_repository": {
                            "full_name": "contributor/carina-provider-aws"
                        }
                    },
                    {
                        "id": 110,
                        "event": "push",
                        "head_sha": "abcdef0123456789abcdef0123456789abcdef01",
                        "head_repository": {
                            "full_name": "other/carina-provider-aws"
                        }
                    },
                    {
                        "id": 111,
                        "head_sha": "abcdef0123456789abcdef0123456789abcdef01",
                        "head_repository": {
                            "full_name": "carina-rs/carina-provider-aws"
                        }
                    },
                    {
                        "id": 112,
                        "event": "push",
                        "head_sha": "abcdef0123456789abcdef0123456789abcdef01",
                        "head_repository": {}
                    }
                ]
            }"#,
        )
        .unwrap();
        let selection = filter_workflow_runs(&source, &test_sha(), response.workflow_runs);

        let error = selection
            .into_eligible_run_ids()
            .expect_err("all ineligible runs must produce an error")
            .to_string();

        assert!(
            error.contains("Only push runs from carina-rs/carina-provider-aws are used"),
            "{error}"
        );
        assert!(
            error.contains(
                "run 109 (event: pull_request, head repository: contributor/carina-provider-aws, head SHA: abcdef0123456789abcdef0123456789abcdef01)"
            ),
            "{error}"
        );
        assert!(
            error.contains(
                "run 110 (event: push, head repository: other/carina-provider-aws, head SHA: abcdef0123456789abcdef0123456789abcdef01)"
            ),
            "{error}"
        );
        assert!(
            error.contains(
                "run 111 (event: <missing>, head repository: carina-rs/carina-provider-aws, head SHA: abcdef0123456789abcdef0123456789abcdef01)"
            ),
            "{error}"
        );
        assert!(
            error.contains(
                "run 112 (event: push, head repository: <missing>, head SHA: abcdef0123456789abcdef0123456789abcdef01)"
            ),
            "{error}"
        );
    }

    fn artifact_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn set_central_directory_uncompressed_size(zip: &mut [u8], size: u32) {
        let header = zip
            .windows(4)
            .position(|window| window == b"PK\x01\x02")
            .expect("central directory header");
        zip[header + 24..header + 28].copy_from_slice(&size.to_le_bytes());
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    const FRESH_HOME_LOCKED_REVISION_BYTES: &[u8] = b"lock-matching revision provider";

    #[derive(Clone, Copy)]
    enum FreshHomeRevisionReplay {
        Available,
        Expired,
        DifferentCommit,
    }

    fn assert_fresh_home_revision_lock_pin(
        mode: LockMode,
        origin_bytes: &[u8],
        populate_caches: bool,
        replay: FreshHomeRevisionReplay,
    ) {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = test_source();
        let source_key = source.source_key();
        let locked_sha256 = sha256_bytes(FRESH_HOME_LOCKED_REVISION_BYTES);
        assert!(
            std::fs::read_dir(user_root.path())
                .unwrap()
                .next()
                .is_none()
        );
        assert!(!crate::user_trust::user_trust_record_exists(
            &user_dirs,
            &locked_sha256,
            &source_key,
        ));

        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: source.clone(),
                revision: TEST_SHA.into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: locked_sha256.clone(),
            registry: None,
        });
        let lock_path = crate::provider_resolver::provider_lock_path(project.path());
        lock_file.save(&lock_path).unwrap();
        let lock_before = std::fs::read(&lock_path).unwrap();
        let lock_model_before = lock_file.to_toml_string().unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.load_lock_file().unwrap().unwrap();
        let wasm_path = cache_path_revision(install_lock.project_dir(), &source, &test_sha());
        assert!(!wasm_path.exists());
        assert!(!user_dirs.plugin_cache_dir().exists());
        if populate_caches {
            let global_path = global_cache_path_revision(&user_dirs, &source, &test_sha()).unwrap();
            for path in [wasm_path.as_path(), global_path.as_path()] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, FRESH_HOME_LOCKED_REVISION_BYTES).unwrap();
                write_revision_cache_metadata_for_test(path, test_artifact_id(42));
                let cached = revision_artifact_cache::read(
                    &ResolvedPath::new(path).unwrap(),
                    test_artifact_id(42),
                )
                .expect("the lock-matching cache must be populated with valid metadata");
                assert_eq!(cached.artifact_id(), test_artifact_id(42));
                assert_eq!(sha256_file(cached.path()).unwrap(), locked_sha256);
            }
            assert!(!user_dirs.trust_record_dir().exists());
        }

        let listed_runs = Cell::new(0);
        let listed_artifacts = Cell::new(0);
        let inspected_ids = RefCell::new(Vec::new());
        let downloaded_ids = RefCell::new(Vec::new());
        let result = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            TEST_SHA,
            "aws",
            mode,
            RevisionGithubOps {
                resolve_ref: || panic!("the committed lock must supply the resolved SHA"),
                list_runs: |sha: CommitSha| {
                    assert_eq!(sha, test_sha());
                    listed_runs.set(listed_runs.get() + 1);
                    Ok(vec![workflow_run_id(7)])
                },
                list_artifacts: |run: WorkflowRunId| {
                    assert_eq!(run, workflow_run_id(7));
                    listed_artifacts.set(listed_artifacts.get() + 1);
                    Ok(vec![
                        artifact("expired-build", 42, true),
                        artifact("replacement-build", 99, false),
                    ])
                },
                artifact_head_sha: |id: ArtifactId| {
                    assert_eq!(id.get(), 42);
                    inspected_ids.borrow_mut().push(id.get());
                    match replay {
                        FreshHomeRevisionReplay::DifferentCommit => Ok(Some(commit_sha(OTHER_SHA))),
                        FreshHomeRevisionReplay::Available | FreshHomeRevisionReplay::Expired => {
                            Ok(Some(test_sha()))
                        }
                    }
                },
                download_artifact: |id: ArtifactId| {
                    assert!(matches!(id.get(), 42 | 99), "unexpected artifact {id}");
                    downloaded_ids.borrow_mut().push(id.get());
                    assert!(!user_dirs.trust_record_dir().exists());
                    if id.get() == 42 && matches!(replay, FreshHomeRevisionReplay::Expired) {
                        return Err(ArtifactDownloadError::missing_or_gone(410));
                    }
                    Ok(artifact_zip(&[("provider.wasm", origin_bytes)]))
                },
            },
        );

        assert_eq!(guarded.to_toml_string().unwrap(), lock_model_before);
        assert_eq!(std::fs::read(&lock_path).unwrap(), lock_before);
        guarded.save().unwrap();
        assert_eq!(std::fs::read(&lock_path).unwrap(), lock_before);
        if origin_bytes != FRESH_HOME_LOCKED_REVISION_BYTES {
            assert!(!user_dirs.trust_record_dir().exists());
            assert!(!crate::user_trust::user_trust_record_exists(
                &user_dirs,
                &locked_sha256,
                &source_key,
            ));
            assert!(!crate::user_trust::user_trust_record_exists(
                &user_dirs,
                &sha256_bytes(origin_bytes),
                &source_key,
            ));
            assert!(!wasm_path.exists());
            let error = result.expect_err("origin bytes must match the committed lock checksum");
            assert!(
                error.contains("sha256")
                    && error.contains(&locked_sha256)
                    && error.contains(&sha256_bytes(origin_bytes)),
                "expected an origin checksum rejection, got: {error}"
            );
        } else {
            let (installed, resolved_sha) = result.unwrap_or_else(|error| {
                panic!("a matching revision lock must work on a fresh HOME: {error}")
            });
            assert_eq!(installed.path().as_path(), wasm_path.as_path());
            assert_eq!(resolved_sha, test_sha());
            assert_eq!(
                std::fs::read(installed.path().as_path()).unwrap(),
                origin_bytes
            );
            assert_eq!(installed.bytes().as_bytes(), origin_bytes);
            assert_eq!(installed.sha256(), locked_sha256);
            assert!(
                matches!(installed.pin(), crate::provider_resolver::LockedProviderPin::Revision {
                artifact_id, ..
            } if artifact_id.get() == 42)
            );
            assert!(crate::user_trust::user_trust_record_exists(
                &user_dirs,
                &locked_sha256,
                &source_key,
            ));
            assert_eq!(trust_record_files(user_dirs.trust_record_dir()).len(), 1);
        }
        let expected_listings = match replay {
            FreshHomeRevisionReplay::Available => 0,
            FreshHomeRevisionReplay::Expired | FreshHomeRevisionReplay::DifferentCommit => 1,
        };
        assert_eq!(listed_runs.get(), expected_listings);
        assert_eq!(listed_artifacts.get(), expected_listings);
        assert_eq!(*inspected_ids.borrow(), vec![42]);
        let expected_downloads = match replay {
            FreshHomeRevisionReplay::Available => vec![42],
            FreshHomeRevisionReplay::Expired => vec![42, 99],
            FreshHomeRevisionReplay::DifferentCommit => vec![99],
        };
        assert_eq!(*downloaded_ids.borrow(), expected_downloads);
    }

    #[test]
    fn fresh_home_lock_pin_revision_normal_replays_origin() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Normal,
            FRESH_HOME_LOCKED_REVISION_BYTES,
            false,
            FreshHomeRevisionReplay::Available,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_locked_replays_origin() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Locked,
            FRESH_HOME_LOCKED_REVISION_BYTES,
            false,
            FreshHomeRevisionReplay::Available,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_locked_rejects_mismatching_origin() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Locked,
            b"changed revision provider",
            false,
            FreshHomeRevisionReplay::Available,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_normal_skips_populated_caches() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Normal,
            FRESH_HOME_LOCKED_REVISION_BYTES,
            true,
            FreshHomeRevisionReplay::Available,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_locked_skips_populated_caches() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Locked,
            FRESH_HOME_LOCKED_REVISION_BYTES,
            true,
            FreshHomeRevisionReplay::Available,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_locked_recovers_expired_artifact_by_content() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Locked,
            FRESH_HOME_LOCKED_REVISION_BYTES,
            false,
            FreshHomeRevisionReplay::Expired,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_locked_rejects_mismatching_expired_replacement() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Locked,
            b"changed revision provider",
            false,
            FreshHomeRevisionReplay::Expired,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_locked_recovers_different_commit_by_content() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Locked,
            FRESH_HOME_LOCKED_REVISION_BYTES,
            false,
            FreshHomeRevisionReplay::DifferentCommit,
        );
    }

    #[test]
    fn fresh_home_lock_pin_revision_locked_rejects_mismatching_different_commit_replacement() {
        assert_fresh_home_revision_lock_pin(
            LockMode::Locked,
            b"changed revision provider",
            false,
            FreshHomeRevisionReplay::DifferentCommit,
        );
    }

    #[test]
    fn verified_revision_download_writes_user_trust_record() {
        let project = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();
        let user_dirs = UserDirs::under(user_root.path());
        let source = test_source();
        let wasm = b"verified revision provider";
        let commit_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/commits/main";
        let runs_url = format!(
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs?head_sha={TEST_SHA}&status=success&event=push&per_page=100"
        );
        let artifacts_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100";
        let zip_url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip";
        let http = FixtureGithubHttp::default()
            .json(commit_url, format!(r#"{{"sha":"{TEST_SHA}"}}"#))
            .json(
                &runs_url,
                format!(
                    r#"{{"workflow_runs":[{{"id":7,"event":"push","head_repository":{{"full_name":"carina-rs/carina-provider-aws"}},"head_sha":"{TEST_SHA}"}}]}}"#
                ),
            )
            .json(
                artifacts_url,
                r#"{"artifacts":[{"id":42,"name":"provider-build","expired":false}]}"#,
            )
            .bytes(zip_url, artifact_zip(&[("provider.wasm", wasm)]));
        let api = GithubApi::new(&http, Some("token"));
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded =
            install_lock.guard_lock_file_for_test(crate::provider_resolver::LockFile::default());

        let (installed, resolved_sha) = resolve_provider_by_revision_with_api(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            &api,
        )
        .unwrap();

        let sha256 = sha256_bytes(wasm);
        assert_eq!(resolved_sha, test_sha());
        assert_eq!(std::fs::read(installed.path().as_path()).unwrap(), wasm);
        assert!(
            crate::user_trust::load_user_verified_identity(
                &user_dirs,
                &sha256,
                &source.source_key(),
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(trust_record_files(user_dirs.trust_record_dir()).len(), 1);
        assert_eq!(
            std::fs::read_to_string(revision_sidecar_path(installed.path().as_path()))
                .unwrap()
                .trim(),
            "42"
        );
    }

    #[test]
    fn revision_global_cache_copy_does_not_write_user_trust_record() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = test_source();
        let wasm = b"cached revision provider";
        let sha = test_sha();
        let global_wasm = global_cache_path_revision(&user_dirs, &source, &sha).unwrap();
        std::fs::create_dir_all(global_wasm.as_path().parent().unwrap()).unwrap();
        std::fs::write(global_wasm.as_path(), wasm).unwrap();
        write_revision_cache_metadata_for_test(global_wasm.as_path(), test_artifact_id(42));
        let cached = revision_artifact_cache::read(
            &carina_core::paths::ResolvedPath::new(global_wasm.as_path()).unwrap(),
            test_artifact_id(42),
        )
        .unwrap();
        let lock_entry: LockEntry<RegistryLock> = LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: source.clone(),
                revision: "main".into(),
                resolved_sha: sha.clone(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        };
        let destination = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &sha,
        );
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let source_key = source.source_key();
        assert!(CacheReusePermit::check(&user_dirs, &lock_entry.sha256, &source_key).is_none());
        assert!(trust_record_files(trust).is_empty());
        crate::verified_artifact::record_test_github_origin_download(
            &user_dirs,
            &source_key,
            &lock_entry.sha256,
            None,
        )
        .unwrap();
        let record_path = trust_record_files(trust).pop().unwrap();
        let record_before = std::fs::read(&record_path).unwrap();
        let permit = CacheReusePermit::check(&user_dirs, &lock_entry.sha256, &source_key).unwrap();
        let installed = verified_revision_artifact::install_project_artifact_from_global_cache(
            &permit,
            &cached,
            &install_lock,
            &destination,
            &lock_entry,
            "aws",
        )
        .unwrap();

        assert_eq!(installed.artifact_id(), test_artifact_id(42));
        assert_eq!(std::fs::read(installed.path().as_path()).unwrap(), wasm);
        assert_eq!(trust_record_files(trust), vec![record_path.clone()]);
        assert_eq!(std::fs::read(&record_path).unwrap(), record_before);
    }

    #[test]
    fn fork_pull_request_revision_run_is_rejected_without_trust_record() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let trust = user_dirs.trust_record_dir();
        std::fs::create_dir_all(trust).unwrap();
        let source = test_source();
        let commit_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/commits/main";
        let runs_url = format!(
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs?head_sha={TEST_SHA}&status=success&event=push&per_page=100"
        );
        let http = FixtureGithubHttp::default()
            .json(commit_url, format!(r#"{{"sha":"{TEST_SHA}"}}"#))
            .json(
                &runs_url,
                format!(
                    r#"{{"workflow_runs":[{{"id":8,"event":"pull_request","head_repository":{{"full_name":"contributor/carina-provider-aws"}},"head_sha":"{TEST_SHA}"}}]}}"#
                ),
            );
        let api = GithubApi::new(&http, Some("token"));
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded =
            install_lock.guard_lock_file_for_test(crate::provider_resolver::LockFile::default());

        let error = resolve_provider_by_revision_with_api(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            &api,
        )
        .expect_err("a fork pull_request run must not be eligible");

        assert!(error.contains("Only push runs"), "{error}");
        assert!(trust_record_files(trust).is_empty());
        assert_eq!(
            http.requests()
                .iter()
                .map(GithubRequest::url)
                .collect::<Vec<_>>(),
            [commit_url, runs_url.as_str()]
        );
    }

    fn assert_resolver_ignores_ineligible_workflow_run(
        rejected_head_repository: &str,
        rejected_head_sha: &str,
    ) {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let commit_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/commits/main";
        let runs_url = format!(
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs?head_sha={TEST_SHA}&status=success&event=push&per_page=100"
        );
        let eligible_artifacts_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100";
        let rejected_artifacts_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/8/artifacts?per_page=100";
        let eligible_zip_url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip";
        let rejected_zip_url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/99/zip";
        let http = FixtureGithubHttp::default()
            .json(commit_url, format!(r#"{{"sha":"{TEST_SHA}"}}"#))
            .json(
                &runs_url,
                format!(
                    r#"{{"workflow_runs":[
                        {{"id":7,"event":"push","head_repository":{{"full_name":"carina-rs/carina-provider-aws"}},"head_sha":"{TEST_SHA}"}},
                        {{"id":8,"event":"push","head_repository":{{"full_name":"{rejected_head_repository}"}},"head_sha":"{rejected_head_sha}"}}
                    ]}}"#
                ),
            )
            .json(
                eligible_artifacts_url,
                r#"{"artifacts":[{"id":42,"name":"eligible-build","expired":false}]}"#,
            )
            .json(
                rejected_artifacts_url,
                r#"{"artifacts":[{"id":99,"name":"rejected-build","expired":false}]}"#,
            )
            .bytes(
                eligible_zip_url,
                artifact_zip(&[("provider.wasm", b"eligible provider")]),
            )
            .bytes(
                rejected_zip_url,
                artifact_zip(&[("provider.wasm", b"ineligible provider")]),
            );
        let api = GithubApi::new(&http, Some("token"));
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded =
            install_lock.guard_lock_file_for_test(crate::provider_resolver::LockFile::default());

        let (installed, resolved_sha) = resolve_provider_by_revision_with_api(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            &api,
        )
        .expect("only the eligible workflow run's build should be selected");

        assert_eq!(resolved_sha, test_sha());
        assert_eq!(
            std::fs::read(installed.path().as_path()).unwrap(),
            b"eligible provider"
        );
        assert!(matches!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap()
                .kind,
            crate::provider_resolver::LockEntryKind::Revision { artifact_id, .. }
                if artifact_id.get() == 42
        ));
        assert!(
            http.requests()
                .iter()
                .all(|request| request.url() != rejected_artifacts_url),
            "the ineligible run must be filtered before artifact inspection"
        );
    }

    #[test]
    fn revision_resolver_filters_other_head_repository_before_artifact_selection() {
        assert_resolver_ignores_ineligible_workflow_run("other/carina-provider-aws", TEST_SHA);
    }

    #[test]
    fn revision_resolver_filters_other_head_sha_before_artifact_selection() {
        assert_resolver_ignores_ineligible_workflow_run("carina-rs/carina-provider-aws", OTHER_SHA);
    }

    #[test]
    fn revision_artifact_selection_uses_zip_contents_not_artifact_name() {
        let wasm = b"provider wasm";
        let selected = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| Ok(vec![artifact("build-output", 42, false)]),
            |artifact_id| {
                assert_eq!(artifact_id.get(), 42);
                Ok(artifact_zip(&[("dist/provider.wasm", wasm)]))
            },
        )
        .unwrap();

        assert_eq!(selected.artifact_id().get(), 42);
        assert_eq!(selected.wasm_bytes(), wasm);
    }

    #[test]
    fn revision_artifact_selection_scans_all_runs_and_artifacts() {
        let selected = select_artifact_from_runs(
            &[workflow_run_id(200), workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |run_id| match run_id.get() {
                200 => Ok(vec![artifact("docs", 1, false)]),
                100 => Ok(vec![
                    artifact("metadata", 2, false),
                    artifact("portable-build", 3, false),
                ]),
                other => panic!("unexpected run {other}"),
            },
            |artifact_id| match artifact_id.get() {
                1 => Ok(artifact_zip(&[("README.txt", b"docs")])),
                2 => Ok(artifact_zip(&[("metadata.json", b"{}")])),
                3 => Ok(artifact_zip(&[("out/provider.wasm", b"selected")])),
                other => panic!("unexpected artifact {other}"),
            },
        )
        .unwrap();

        assert_eq!(selected.artifact_id().get(), 3);
        assert_eq!(selected.wasm_bytes(), b"selected");
    }

    #[test]
    fn revision_artifact_selection_sees_conflicting_wasm_on_second_artifact_page() {
        let source = test_source();
        let repo = RepoSlug::try_from(&source).unwrap();
        let first = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100";
        let second = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100&page=2";
        let first_zip =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/41/zip";
        let second_zip =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip";
        let http = FixtureGithubHttp::default()
            .json_with_headers(
                first,
                r#"{"artifacts":[{"id":41,"name":"first-build","expired":false}]}"#,
                &[("Link", format!("<{second}>; rel=\"next\""))],
            )
            .json(
                second,
                r#"{"artifacts":[{"id":42,"name":"second-build","expired":false}]}"#,
            )
            .bytes(
                first_zip,
                artifact_zip(&[("provider.wasm", b"first provider")]),
            )
            .bytes(
                second_zip,
                artifact_zip(&[("provider.wasm", b"second provider")]),
            );
        let api = GithubApi::new(&http, Some("token"));

        let error = select_artifact_from_runs(
            &[workflow_run_id(7)],
            &source,
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |run_id| fetch_run_artifacts(&repo, run_id, &api),
            |artifact_id| download_artifact_zip(&repo, artifact_id, &api),
        )
        .expect_err("a conflicting .wasm on page 2 must make selection ambiguous");

        assert!(error.contains("first-build: provider.wasm"), "{error}");
        assert!(error.contains("second-build: provider.wasm"), "{error}");
        assert_eq!(
            http.requests()
                .iter()
                .map(GithubRequest::url)
                .collect::<Vec<_>>(),
            [first, second, first_zip, second_zip]
        );
    }

    #[test]
    fn revision_artifact_selection_no_wasm_lists_all_artifact_names() {
        let error = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| {
                Ok(vec![
                    artifact("docs", 1, false),
                    artifact("metadata", 2, false),
                ])
            },
            |artifact_id| match artifact_id.get() {
                1 => Ok(artifact_zip(&[("README.md", b"docs")])),
                2 => Ok(artifact_zip(&[("metadata.json", b"{}")])),
                other => panic!("unexpected artifact {other}"),
            },
        )
        .unwrap_err();

        assert!(error.contains("docs"), "{error}");
        assert!(error.contains("metadata"), "{error}");
    }

    #[test]
    fn revision_artifact_selection_multiple_artifacts_lists_each_wasm() {
        let error = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| {
                Ok(vec![
                    artifact("linux-build", 1, false),
                    artifact("macos-build", 2, false),
                ])
            },
            |artifact_id| match artifact_id.get() {
                1 => Ok(artifact_zip(&[("dist/linux.wasm", b"linux")])),
                2 => Ok(artifact_zip(&[("dist/macos.wasm", b"macos")])),
                other => panic!("unexpected artifact {other}"),
            },
        )
        .unwrap_err();

        assert!(error.contains("linux-build: dist/linux.wasm"), "{error}");
        assert!(error.contains("macos-build: dist/macos.wasm"), "{error}");
    }

    #[test]
    fn revision_artifact_selection_identical_wasm_uses_newest_run() {
        let wasm = b"same provider build";
        let selected = select_artifact_from_runs(
            &[workflow_run_id(200), workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |run_id| match run_id.get() {
                200 => Ok(vec![artifact("newer-build", 2, false)]),
                100 => Ok(vec![artifact("older-build", 1, false)]),
                other => panic!("unexpected run {other}"),
            },
            |artifact_id| match artifact_id.get() {
                2 => Ok(artifact_zip(&[("dist/provider.wasm", wasm)])),
                1 => Ok(artifact_zip(&[("release/provider.wasm", wasm)])),
                other => panic!("unexpected artifact {other}"),
            },
        )
        .expect("identical WASM bytes are one candidate");

        assert_eq!(selected.artifact_id().get(), 2);
        assert_eq!(selected.wasm_bytes(), wasm);
    }

    #[test]
    fn revision_artifact_identical_wasm_entries_are_selectable_and_replayable() {
        let wasm = b"same provider build";
        let zip = artifact_zip(&[("dist/provider.wasm", wasm), ("pkg/provider.wasm", wasm)]);
        let selected = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| Ok(vec![artifact("build-output", 42, false)]),
            |_| Ok(zip.clone()),
        )
        .expect("byte-identical entries are one distinct WASM content");

        let replayed = replay_locked_artifact(
            &test_source(),
            &test_sha(),
            test_artifact_id(42),
            |_| Ok(Some(test_sha())),
            |_| Ok(zip.clone()),
        )
        .expect("byte-identical entries must replay");

        assert_eq!(selected.artifact_id().get(), 42);
        assert_eq!(selected.wasm_bytes(), wasm);
        assert_eq!(replayed.artifact_id().get(), 42);
        assert_eq!(replayed.wasm_bytes(), wasm);
    }

    #[test]
    fn revision_artifact_selection_multiple_wasm_in_one_artifact_lists_each_entry() {
        let zip = artifact_zip(&[
            ("dist/provider.wasm", b"one"),
            ("fixtures/helper.wasm", b"two"),
        ]);
        let selection_error = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| Ok(vec![artifact("build-output", 1, false)]),
            |_| Ok(zip.clone()),
        )
        .unwrap_err();

        assert!(
            selection_error.contains("build-output: dist/provider.wasm"),
            "{selection_error}"
        );
        assert!(
            selection_error.contains("build-output: fixtures/helper.wasm"),
            "{selection_error}"
        );

        let replay_error = match replay_locked_artifact(
            &test_source(),
            &test_sha(),
            test_artifact_id(1),
            |_| Ok(Some(test_sha())),
            |_| Ok(zip.clone()),
        )
        .expect_err("different WASM contents must not replay")
        {
            LockedReplayError::InvalidArtifact(message) => message,
            error => panic!("unexpected replay error: {error:?}"),
        };

        assert!(
            replay_error.contains("dist/provider.wasm"),
            "{replay_error}"
        );
        assert!(
            replay_error.contains("fixtures/helper.wasm"),
            "{replay_error}"
        );
    }

    #[test]
    fn revision_artifact_selection_rejects_oversized_listing_without_downloading() {
        let repo = RepoSlug::try_from(&test_source()).unwrap();
        let listing_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100";
        let http = FixtureGithubHttp::default().json(
            listing_url,
            r#"{"artifacts":[{"id":42,"name":"huge-build","expired":false,"size_in_bytes":536870913}]}"#,
        );
        let api = GithubApi::new(&http, Some("token"));

        let error = select_artifact_from_runs(
            &[workflow_run_id(7)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |run_id| fetch_run_artifacts(&repo, run_id, &api),
            |artifact_id| download_artifact_zip(&repo, artifact_id, &api),
        )
        .unwrap_err();

        assert!(error.contains("huge-build"), "{error}");
        assert!(error.contains("536870913"), "{error}");
        assert!(error.contains("512 MiB"), "{error}");
        assert_eq!(
            http.requests()
                .iter()
                .map(GithubRequest::url)
                .collect::<Vec<_>>(),
            [listing_url]
        );
    }

    #[test]
    fn revision_artifact_selection_only_expired_artifacts_reports_expired() {
        let project_dir = Path::new("infra/project");
        let error = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(project_dir).unwrap(),
            RevisionArtifactPinState::Pinned,
            |_| {
                Ok(vec![
                    artifact("first-build", 1, true),
                    artifact("second-build", 2, true),
                ])
            },
            |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                panic!("expired artifacts must not be downloaded")
            },
        )
        .unwrap_err();

        assert!(error.contains("expired"), "{error}");
        assert!(error.contains("first-build"), "{error}");
        assert!(error.contains("second-build"), "{error}");
        assert_eq!(
            error,
            format!(
                "All artifacts in successful workflow runs for {}@{} have expired: first-build, second-build. Re-run CI for this commit or push a new commit (or point `revision` at one). After pushing or choosing a new commit, run `{}`. If the rebuilt artifact differs from the pinned sha256, remove this provider's entry from carina-providers.lock and run `{}`. Removing the entry also removes the consent to the provider's egress hosts and credential variables, so `{}` asks for it again.",
                test_source(),
                test_sha(),
                ProjectCommand::for_display_path(
                    "init --upgrade",
                    ResolvedPath::new(project_dir).unwrap().display()
                ),
                ProjectCommand::for_display_path(
                    "init",
                    ResolvedPath::new(project_dir).unwrap().display()
                ),
                ProjectCommand::for_display_path(
                    "init",
                    ResolvedPath::new(project_dir).unwrap().display()
                ),
            )
        );
    }

    #[test]
    fn revision_artifact_first_use_expiry_remedy_does_not_claim_a_sha256_pin() {
        let lock_file = crate::provider_resolver::LockFile::default();
        let source = test_source();
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &source.source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let error = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &source,
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new("infra/project")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(100)]),
            |_| Ok(vec![artifact("expired-build", 1, true)]),
            |_| panic!("first-use selection must not inspect locked artifact metadata"),
            |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                panic!("expired artifacts must not be downloaded")
            },
        )
        .unwrap_err();

        let project_dir = ResolvedPath::new(Path::new("infra/project")).unwrap();
        let init = ProjectCommand::for_display_path("init", project_dir.display());
        assert_eq!(
            error,
            format!(
                "All artifacts in successful workflow runs for {source}@{} have expired: expired-build. Re-run CI for this commit or push a new commit (or point `revision` at one). Then run `{init}` again.",
                test_sha(),
            )
        );
        assert!(error.contains("expired-build"), "{error}");
        assert!(!error.contains("pinned sha256"), "{error}");
        assert!(!error.contains("Removing the entry"), "{error}");
        assert!(
            error.contains(&format!(
                "carina init {}",
                carina_core::paths::DisplayPath::new("infra/project").unwrap()
            )),
            "{error}"
        );
    }

    #[test]
    fn upgrade_pinned_sha_expiry_keeps_the_pinned_remedy() {
        let source = test_source();
        let sha = test_sha();
        let project_dir = ResolvedPath::new(Path::new("infra/project")).unwrap();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: sha.clone(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"locked provider"),
            registry: None,
        });
        let pin =
            lookup_revision_artifact_pin(&lock_file, &source.source_key(), "main", &sha, "aws");

        let error = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(&source, &sha, &project_dir),
            LockMode::Upgrade,
            || Ok(vec![workflow_run_id(100)]),
            |_| Ok(vec![artifact("expired-build", 42, true)]),
            |_| panic!("upgrade must not inspect locked artifact metadata"),
            |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                panic!("expired artifacts must not be downloaded")
            },
        )
        .unwrap_err();

        let init = ProjectCommand::for_display_path("init", project_dir.display());
        let upgrade = ProjectCommand::for_display_path("init --upgrade", project_dir.display());
        assert_eq!(
            error,
            format!(
                "All artifacts in successful workflow runs for {source}@{sha} have expired: expired-build. Re-run CI for this commit or push a new commit (or point `revision` at one). After pushing or choosing a new commit, run `{upgrade}`. If the rebuilt artifact differs from the pinned sha256, remove this provider's entry from carina-providers.lock and run `{init}`. Removing the entry also removes the consent to the provider's egress hosts and credential variables, so `{init}` asks for it again."
            )
        );
    }

    #[test]
    fn candidate_download_error_has_one_download_prefix() {
        let source = test_source();
        let repo = RepoSlug::try_from(&source).unwrap();
        let url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip";
        let http = FixtureGithubHttp::default().response(
            url,
            500,
            r#"{"message":"upstream failure"}"#,
            &[],
        );
        let api = GithubApi::new(&http, Some("token"));

        let error = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &source,
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| Ok(vec![artifact("provider-build", 42, false)]),
            |artifact_id| download_artifact_zip(&repo, artifact_id, &api),
        )
        .unwrap_err();

        assert_eq!(error.matches("Failed to download").count(), 1, "{error}");
    }

    #[test]
    fn revision_artifact_selection_no_wasm_lists_expired_artifacts_too() {
        let error = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| {
                Ok(vec![
                    artifact("docs", 1, false),
                    artifact("provider-build", 2, true),
                ])
            },
            |artifact_id| match artifact_id.get() {
                1 => Ok(artifact_zip(&[("README.md", b"docs")])),
                other => panic!("expired artifact {other} must not be downloaded"),
            },
        )
        .unwrap_err();

        assert!(error.contains("docs"), "{error}");
        assert!(error.contains("provider-build"), "{error}");
        assert!(error.contains("expired"), "{error}");
    }

    #[test]
    fn revision_artifact_selection_rejects_declared_oversized_wasm_entry() {
        let mut zip = artifact_zip(&[("dist/provider.wasm", b"small")]);
        set_central_directory_uncompressed_size(&mut zip, 256 * 1024 * 1024 + 1);

        let error = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &test_source(),
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            RevisionArtifactPinState::Unpinned,
            |_| Ok(vec![artifact("provider-build", 1, false)]),
            |_| Ok(zip.clone()),
        )
        .unwrap_err();

        assert!(error.contains("provider-build"), "{error}");
        assert!(error.contains("dist/provider.wasm"), "{error}");
        assert!(error.contains("256 MiB"), "{error}");
    }

    #[test]
    fn wasm_entry_reader_caps_bytes_when_zip_underreports_size() {
        let mut zip = artifact_zip(&[("dist/provider.wasm", b"12345")]);
        set_central_directory_uncompressed_size(&mut zip, 1);

        let error = wasm_entries_with_limit(zip, 4).unwrap_err();

        assert!(error.contains("dist/provider.wasm"), "{error}");
        assert!(error.contains("exceeds"), "{error}");
    }

    #[test]
    fn revision_artifact_locked_replay_skips_run_listing() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );
        let listed_runs = Cell::new(false);

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || {
                listed_runs.set(true);
                Ok(vec![workflow_run_id(100)])
            },
            |_| panic!("locked replay must not fetch run artifacts"),
            |_| Ok(Some(test_sha())),
            |artifact_id| {
                assert_eq!(artifact_id.get(), 42);
                Ok(artifact_zip(&[("provider.wasm", wasm)]))
            },
        )
        .unwrap();

        assert!(!listed_runs.get());
        assert_eq!(selected.artifact_id().get(), 42);
        assert_eq!(selected.wasm_bytes(), wasm);
    }

    #[test]
    fn revision_artifact_locked_replay_without_head_sha_uses_pinned_download() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || -> Result<Vec<WorkflowRunId>, String> {
                panic!("missing replay metadata must not force run discovery")
            },
            |_| panic!("missing replay metadata must not list candidate artifacts"),
            |_| Ok(None),
            |artifact_id| {
                assert_eq!(artifact_id.get(), 42);
                Ok(artifact_zip(&[("provider.wasm", wasm)]))
            },
        )
        .expect("the sha256 pin is sufficient when artifact head_sha is absent");

        assert_eq!(selected.artifact_id().get(), 42);
        assert_eq!(selected.wasm_bytes(), wasm);
        assert!(selected.recovery().is_none());
    }

    fn assert_revision_artifact_recovery_mode(mode: LockMode, expected_artifact_id: u64) {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let wasm = b"locked provider";
        let locked_sha256 = sha256_bytes(wasm);
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: locked_sha256.clone(),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let lock_path = crate::provider_resolver::provider_lock_path(project.path());
        let lock_model_before = lock_file.to_toml_string().unwrap();
        lock_file.save(&lock_path).unwrap();
        let lock_before = std::fs::read(&lock_path).unwrap();
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.load_lock_file().unwrap().unwrap();

        let (installed, resolved_sha) = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            mode,
            RevisionGithubOps {
                resolve_ref: || panic!("a locked revision SHA must be reused"),
                list_runs: |_: CommitSha| Ok(vec![workflow_run_id(100)]),
                list_artifacts: |_| Ok(vec![artifact("replacement-build", 99, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |artifact_id: ArtifactId| match artifact_id.get() {
                    42 => Err(ArtifactDownloadError::missing_or_gone(404)),
                    99 => Ok(artifact_zip(&[("provider.wasm", wasm)])),
                    other => panic!("unexpected artifact {other}"),
                },
            },
        )
        .expect("matching content should recover an unavailable pin");

        assert_eq!(resolved_sha, test_sha());
        assert_eq!(std::fs::read(installed.path().as_path()).unwrap(), wasm);
        let entry = guarded
            .find_by_source_key_and_sha(&source.source_key(), &test_sha())
            .unwrap();
        assert_eq!(entry.sha256, locked_sha256);
        assert!(matches!(
            entry.kind,
            crate::provider_resolver::LockEntryKind::Revision {
                artifact_id,
                ..
            } if artifact_id.get() == expected_artifact_id
        ));

        guarded.save().unwrap();
        if mode == LockMode::Locked {
            assert_eq!(guarded.to_toml_string().unwrap(), lock_model_before);
            assert_eq!(std::fs::read(&lock_path).unwrap(), lock_before);
        }
        let persisted = install_lock.load_lock_file().unwrap().unwrap();
        let persisted_entry = persisted
            .find_by_source_key_and_sha(&source.source_key(), &test_sha())
            .unwrap();
        assert_eq!(persisted_entry.sha256, locked_sha256);
        assert!(matches!(
            persisted_entry.kind,
            crate::provider_resolver::LockEntryKind::Revision {
                artifact_id,
                ..
            } if artifact_id.get() == expected_artifact_id
        ));
    }

    #[test]
    fn revision_artifact_recovery_locked_mode_installs_without_updating_lock() {
        assert_revision_artifact_recovery_mode(LockMode::Locked, 42);
    }

    #[test]
    fn revision_artifact_recovery_normal_mode_updates_artifact_id() {
        assert_revision_artifact_recovery_mode(LockMode::Normal, 99);
    }

    fn assert_locked_recovery_then_warm_cache_updates_artifact_id(global_cache_only: bool) {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Locked,
            RevisionGithubOps {
                resolve_ref: || panic!("locked mode must reuse the pinned commit"),
                list_runs: |_: CommitSha| Ok(vec![workflow_run_id(100)]),
                list_artifacts: |_| Ok(vec![artifact("replacement-build", 99, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |artifact_id: ArtifactId| match artifact_id.get() {
                    42 => Err(ArtifactDownloadError::missing_or_gone(404)),
                    99 => Ok(artifact_zip(&[("provider.wasm", wasm)])),
                    other => panic!("unexpected artifact {other}"),
                },
            },
        )
        .unwrap();

        assert!(matches!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap()
                .kind,
            crate::provider_resolver::LockEntryKind::Revision { artifact_id, .. }
                if artifact_id.get() == 42
        ));

        if global_cache_only {
            std::fs::remove_dir_all(project.path().join(".carina/providers")).unwrap();
        }

        resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            RevisionGithubOps {
                resolve_ref: || panic!("normal mode must reuse the pinned commit"),
                list_runs: |_: CommitSha| panic!("a warm cache must skip run listing"),
                list_artifacts: |_| panic!("a warm cache must skip artifact listing"),
                artifact_head_sha: |_| panic!("a warm cache must skip artifact metadata"),
                download_artifact: |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                    panic!("a warm cache must skip artifact download")
                },
            },
        )
        .unwrap();

        assert!(matches!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap()
                .kind,
            crate::provider_resolver::LockEntryKind::Revision { artifact_id, .. }
                if artifact_id.get() == 99
        ));
    }

    #[test]
    fn locked_recovery_then_normal_init_repins_from_project_cache() {
        assert_locked_recovery_then_warm_cache_updates_artifact_id(false);
    }

    #[test]
    fn locked_recovery_then_normal_init_repins_from_global_cache() {
        assert_locked_recovery_then_warm_cache_updates_artifact_id(true);
    }

    #[test]
    fn revision_artifact_recovery_notice_describes_the_lock_policy_on_one_line() {
        let project_dir = Path::new("infra/project");
        let recovery = RevisionArtifactRecovery::unavailable(test_artifact_id(42));
        let locked = revision_artifact_recovery_notice(
            &recovery,
            test_artifact_id(99),
            LockMode::Locked,
            project_dir,
        )
        .unwrap();
        assert_eq!(
            locked,
            format!(
                "Pinned artifact 42 was unavailable; the artifact with the same sha256 was \
                 re-selected (99). Running `{}` updates the lock.",
                ProjectCommand::new("init", project_dir)
            )
        );
        assert!(
            locked.contains(&project_dir.display().to_string()),
            "{locked}"
        );
        assert!(!locked.contains('\n'));

        let normal = revision_artifact_recovery_notice(
            &recovery,
            test_artifact_id(99),
            LockMode::Normal,
            project_dir,
        )
        .unwrap();
        assert_eq!(
            normal,
            "Pinned artifact 42 was unavailable; the artifact with the same sha256 was \
             re-selected (99). The lock was updated."
        );
        assert!(!normal.contains('\n'));
        assert_eq!(
            revision_artifact_recovery_notice(
                &recovery,
                test_artifact_id(99),
                LockMode::Upgrade,
                project_dir,
            )
            .unwrap(),
            normal
        );
    }

    #[test]
    fn revision_artifact_recovery_notice_keeps_the_different_commit_reason() {
        let recovery = RevisionArtifactRecovery::different_commit(
            test_artifact_id(42),
            &commit_sha(OTHER_SHA),
            &test_sha(),
        );

        let notice = revision_artifact_recovery_notice(
            &recovery,
            test_artifact_id(99),
            LockMode::Normal,
            Path::new("."),
        )
        .unwrap();

        assert!(
            notice.contains(&format!("artifact 42 belongs to commit {OTHER_SHA}")),
            "{notice}"
        );
        assert!(notice.contains(TEST_SHA), "{notice}");
        assert!(notice.ends_with("The lock was updated."), "{notice}");
    }

    #[test]
    fn revision_artifact_recovery_notice_omits_same_artifact_reselection() {
        let recovery = RevisionArtifactRecovery::unavailable(test_artifact_id(42));

        assert!(
            revision_artifact_recovery_notice(
                &recovery,
                test_artifact_id(42),
                LockMode::Normal,
                Path::new("."),
            )
            .is_none(),
            "the same artifact ID must produce neither a notice nor a lock-update report"
        );
    }

    #[test]
    fn revision_artifact_missing_locked_artifact_recovers_by_content() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        for status in [404, 410] {
            let mut lock_file = crate::provider_resolver::LockFile::default();
            lock_file.upsert(LockEntry {
                name: "aws".into(),
                kind: crate::provider_resolver::LockEntryKind::Revision {
                    source: test_github_source(TEST_SOURCE),
                    revision: "main".into(),
                    resolved_sha: test_sha(),
                    artifact_id: test_artifact_id(42),
                },
                sha256: sha256_bytes(wasm),
                registry: None,
            });
            record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
            let pin = lookup_revision_artifact_pin(
                &lock_file,
                &test_source().source_key(),
                "main",
                &test_sha(),
                "aws",
            );
            let downloads = RefCell::new(Vec::new());

            let selected = resolve_revision_artifact(
                &pin,
                RevisionArtifactLocation::new(
                    &test_source(),
                    &test_sha(),
                    &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
                ),
                LockMode::Normal,
                || Ok(vec![workflow_run_id(100)]),
                |_| Ok(vec![artifact("replacement-build", 99, false)]),
                |_| Ok(Some(test_sha())),
                |artifact_id| {
                    downloads.borrow_mut().push(artifact_id);
                    match artifact_id.get() {
                        42 => Err(ArtifactDownloadError::missing_or_gone(status)),
                        99 => Ok(artifact_zip(&[("provider.wasm", wasm)])),
                        other => panic!("unexpected artifact {other}"),
                    }
                },
            )
            .expect("a missing pinned artifact should be recovered by matching content");

            assert_eq!(
                downloads
                    .into_inner()
                    .into_iter()
                    .map(ArtifactId::get)
                    .collect::<Vec<_>>(),
                vec![42, 99]
            );
            assert_eq!(selected.artifact_id().get(), 99);
            assert_eq!(selected.wasm_bytes(), wasm);

            let project = tempfile::tempdir().unwrap();
            let source = test_source();
            let destination = cache_path_revision(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                &source,
                &test_sha(),
            );
            let install_lock = ProviderInstallLock::acquire(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            )
            .unwrap();
            let (verified, verified_pin) = match verified_revision_artifact::publish_download(
                &user_dirs,
                &selected,
                &install_lock,
                &destination,
                pin,
                "aws",
            )
            .unwrap()
            {
                PublishedRevisionArtifact::Pinned { artifact, pin } => (artifact, pin),
                PublishedRevisionArtifact::FirstUse(_) => {
                    panic!("recovery must retain the existing hash pin")
                }
            };
            let mut guarded = install_lock.guard_lock_file_for_test(lock_file);
            guarded.upsert(revision_lock_entry(
                &source,
                &verified,
                &verified_pin.revision,
                &verified_pin.resolved_sha,
            ));
            let recorded = guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap();
            assert_eq!(recorded.sha256, sha256_bytes(wasm));
            assert!(matches!(
                &recorded.kind,
                crate::provider_resolver::LockEntryKind::Revision {
                    artifact_id,
                    ..
                } if artifact_id.get() == 99
            ));
        }
    }

    #[test]
    fn revision_artifact_missing_metadata_recovers_without_downloading_the_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(100)]),
            |_| Ok(vec![artifact("replacement-build", 99, false)]),
            |artifact_id| {
                assert_eq!(artifact_id.get(), 42);
                Err(ArtifactDownloadError::missing_or_gone(404))
            },
            |artifact_id| {
                assert_eq!(artifact_id.get(), 99);
                Ok(artifact_zip(&[("provider.wasm", wasm)]))
            },
        )
        .expect("missing locked-artifact metadata should recover by pinned-commit content");

        assert_eq!(selected.artifact_id().get(), 99);
        assert_eq!(selected.recovery().unwrap().artifact_id().get(), 42);
    }

    #[test]
    fn revision_artifact_metadata_transport_error_fails_closed() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let error = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || -> Result<Vec<WorkflowRunId>, String> {
                panic!("metadata failure must not enter recovery")
            },
            |_| panic!("metadata failure must not list candidate artifacts"),
            |_| {
                Err(ArtifactDownloadError::Other(
                    "simulated metadata transport failure".to_string(),
                ))
            },
            |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                panic!("metadata failure must not download the locked artifact")
            },
        )
        .unwrap_err();

        assert!(
            error.contains("simulated metadata transport failure"),
            "{error}"
        );
        assert!(error.contains("Retry"), "{error}");
    }

    #[test]
    fn revision_artifact_different_commit_recovery_carries_reason_to_notice() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(7)]),
            |_| Ok(vec![artifact("replacement-build", 99, false)]),
            |_| Ok(Some(commit_sha(OTHER_SHA))),
            |artifact_id| {
                assert_eq!(artifact_id.get(), 99);
                Ok(artifact_zip(&[("provider.wasm", wasm)]))
            },
        )
        .expect("a cross-commit artifact ID should recover by pinned content");
        let recovery = selected.recovery().unwrap();
        let notice = revision_artifact_recovery_notice(
            recovery,
            selected.artifact_id(),
            LockMode::Normal,
            Path::new("."),
        )
        .unwrap();

        assert!(notice.contains(OTHER_SHA), "{notice}");
        assert!(notice.contains(TEST_SHA), "{notice}");
    }

    #[test]
    fn revision_artifact_same_id_recovery_has_no_notice_or_lock_update_report() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );
        let download_count = Cell::new(0);

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(7)]),
            |_| Ok(vec![artifact("same-build", 42, false)]),
            |_| Ok(Some(test_sha())),
            |_| {
                let call = download_count.get();
                download_count.set(call + 1);
                if call == 0 {
                    Err(ArtifactDownloadError::missing_or_gone(404))
                } else {
                    Ok(artifact_zip(&[("provider.wasm", wasm)]))
                }
            },
        )
        .expect("the same artifact can be rediscovered after a transient missing response");

        assert_eq!(download_count.get(), 2);
        assert_eq!(selected.artifact_id().get(), 42);
        assert!(
            revision_artifact_recovery_notice(
                selected.recovery().unwrap(),
                selected.artifact_id(),
                LockMode::Normal,
                Path::new("."),
            )
            .is_none()
        );
    }

    #[test]
    fn revision_artifact_from_another_commit_recovers_before_downloading_the_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());

        let metadata_url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42";
        let locked_zip_url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip";
        let runs_url = format!(
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs?head_sha={TEST_SHA}&status=success&event=push&per_page=100"
        );
        let artifacts_url = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100";
        let replacement_zip_url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/99/zip";
        let http = FixtureGithubHttp::default()
            .json(
                metadata_url,
                format!(
                    r#"{{"id":42,"name":"wrong-commit","expired":false,"workflow_run":{{"head_sha":"{OTHER_SHA}"}}}}"#
                ),
            )
            .bytes(
                locked_zip_url,
                artifact_zip(&[("provider.wasm", b"provider from another commit")]),
            )
            .json(
                &runs_url,
                format!(
                    r#"{{"workflow_runs":[{{"id":7,"event":"push","head_repository":{{"full_name":"carina-rs/carina-provider-aws"}},"head_sha":"{TEST_SHA}"}}]}}"#
                ),
            )
            .json(
                artifacts_url,
                r#"{"artifacts":[{"id":99,"name":"replacement-build","expired":false}]}"#,
            )
            .bytes(
                replacement_zip_url,
                artifact_zip(&[("provider.wasm", wasm)]),
            );
        let api = GithubApi::new(&http, Some("token"));
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let (installed, resolved_sha) = resolve_provider_by_revision_with_api(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Normal,
            &api,
        )
        .expect("an artifact ID from another commit must recover by hash at the pinned commit");

        assert_eq!(resolved_sha, test_sha());
        assert_eq!(std::fs::read(installed.path().as_path()).unwrap(), wasm);
        assert!(matches!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &test_sha())
                .unwrap()
                .kind,
            crate::provider_resolver::LockEntryKind::Revision { artifact_id, .. }
                if artifact_id.get() == 99
        ));
        let requests = http.requests();
        assert!(requests.iter().any(|request| request.url() == metadata_url));
        assert!(
            requests
                .iter()
                .all(|request| request.url() != locked_zip_url),
            "the cross-commit artifact must not be downloaded"
        );
    }

    #[test]
    fn revision_artifact_missing_locked_artifact_rejects_different_content() {
        let user_dirs = carina_core::TestUserDirs::new();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"locked provider"),
            registry: None,
        });
        let source = test_source();
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &source.source_key(),
            "main",
            &test_sha(),
            "aws",
        );
        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &source,
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(100)]),
            |_| Ok(vec![artifact("replacement-build", 99, false)]),
            |_| Ok(Some(test_sha())),
            |artifact_id| match artifact_id.get() {
                42 => Err(ArtifactDownloadError::missing_or_gone(404)),
                99 => Ok(artifact_zip(&[("provider.wasm", b"changed provider")])),
                other => panic!("unexpected artifact {other}"),
            },
        )
        .unwrap();
        let project = tempfile::tempdir().unwrap();
        let destination = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let staged = stage_selected_artifact(&install_lock, &destination, &selected).unwrap();

        let error = publish_revision_download(staged, pin)
            .expect_err("recovered content must match the existing hash pin");

        assert!(
            error.contains("does not match the sha256 pinned"),
            "{error}"
        );
        assert!(!destination.as_path().exists());
    }

    #[test]
    fn revision_artifact_expired_locked_artifact_recovers_by_content() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(100)]),
            |_| {
                Ok(vec![
                    artifact("expired-build", 42, true),
                    artifact("replacement-build", 99, false),
                ])
            },
            |_| Ok(Some(test_sha())),
            |artifact_id| match artifact_id.get() {
                42 => Err(ArtifactDownloadError::Other(
                    "simulated non-status download failure".to_string(),
                )),
                99 => Ok(artifact_zip(&[("provider.wasm", wasm)])),
                other => panic!("unexpected artifact {other}"),
            },
        )
        .expect("metadata marking the pin expired should allow content recovery");

        assert_eq!(selected.artifact_id().get(), 99);
        assert_eq!(selected.wasm_bytes(), wasm);
    }

    #[test]
    fn revision_artifact_expired_pin_is_found_on_second_artifact_page() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        let source = test_source();
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let repo = RepoSlug::try_from(&source).unwrap();
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &source.source_key(),
            "main",
            &test_sha(),
            "aws",
        );
        let first = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100";
        let second = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100&page=2";
        let http = FixtureGithubHttp::default()
            .json_with_headers(
                first,
                r#"{"artifacts":[{"id":99,"name":"replacement-build","expired":false}]}"#,
                &[("Link", format!("<{second}>; rel=\"next\""))],
            )
            .json(
                second,
                r#"{"artifacts":[{"id":42,"name":"expired-pin","expired":true}]}"#,
            );
        let api = GithubApi::new(&http, Some("token"));

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &source,
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(7)]),
            |run_id| fetch_run_artifacts(&repo, run_id, &api),
            |_| Ok(Some(test_sha())),
            |artifact_id| match artifact_id.get() {
                42 => Err(ArtifactDownloadError::Other(
                    "simulated transport failure".to_string(),
                )),
                99 => Ok(artifact_zip(&[("provider.wasm", wasm)])),
                other => panic!("unexpected artifact {other}"),
            },
        )
        .expect("an expired pin on page 2 must allow content recovery");

        assert_eq!(selected.artifact_id().get(), 99);
        assert_eq!(selected.recovery().unwrap().artifact_id().get(), 42);
        assert_eq!(
            http.requests()
                .iter()
                .map(GithubRequest::url)
                .collect::<Vec<_>>(),
            [first, second]
        );
    }

    #[test]
    fn revision_artifact_locked_download_failure_does_not_recommend_rerunning_ci() {
        let user_dirs = carina_core::TestUserDirs::new();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let error = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || Ok(vec![workflow_run_id(100)]),
            |_| Ok(vec![artifact("still-current", 42, false)]),
            |_| Ok(Some(test_sha())),
            |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                Err(ArtifactDownloadError::Other(
                    "simulated transport failure".to_string(),
                ))
            },
        )
        .unwrap_err();

        assert!(error.contains("simulated transport failure"), "{error}");
        assert!(!error.contains("re-run CI"), "{error}");
    }

    #[test]
    fn locked_artifact_auth_error_has_no_retry_hint_or_doubled_prefix() {
        let source = test_source();
        let repo = RepoSlug::try_from(&source).unwrap();
        let url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip";

        for status in [401, 403] {
            let http = FixtureGithubHttp::default().response(
                url,
                status,
                r#"{"message":"access denied"}"#,
                &[],
            );
            let api = GithubApi::new(&http, Some("token"));
            let download_error =
                download_artifact_zip(&repo, test_artifact_id(42), &api).unwrap_err();
            let error = locked_artifact_error(
                LockedArtifactOperation::Download,
                &source,
                &test_sha(),
                test_artifact_id(42),
                &download_error,
            );

            assert_eq!(error.matches("Failed to download").count(), 1, "{error}");
            assert!(!error.contains("Retry"), "{error}");
        }
    }

    #[test]
    fn locked_artifact_rate_limit_responses_keep_the_retry_hint() {
        let source = test_source();
        let repo = RepoSlug::try_from(&source).unwrap();
        let url =
            "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip";
        let cases = [
            (403, vec![("x-ratelimit-remaining", "0".to_string())]),
            (403, vec![("retry-after", "60".to_string())]),
            (429, vec![("retry-after", "60".to_string())]),
        ];

        for (status, headers) in cases {
            let http = FixtureGithubHttp::default().response(
                url,
                status,
                r#"{"message":"API rate limit exceeded"}"#,
                &headers,
            );
            let api = GithubApi::new(&http, Some("token"));
            let download_error =
                download_artifact_zip(&repo, test_artifact_id(42), &api).unwrap_err();
            assert!(
                matches!(&download_error, ArtifactDownloadError::RateLimited(_)),
                "status {status}: {download_error}"
            );
            let error = locked_artifact_error(
                LockedArtifactOperation::Download,
                &source,
                &test_sha(),
                test_artifact_id(42),
                &download_error,
            );

            assert!(error.contains("Retry"), "status {status}: {error}");
        }
    }

    #[test]
    fn locked_artifact_body_size_error_has_no_retry_hint() {
        let download_error = ArtifactDownloadError::from_github(
            GithubApiError::ResponseBodyTooLarge {
                url: "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/artifacts/42/zip"
                    .into(),
                limit: MAX_ARTIFACT_ZIP_COMPRESSED_SIZE,
            },
        );

        let error = locked_artifact_error(
            LockedArtifactOperation::Download,
            &test_source(),
            &test_sha(),
            test_artifact_id(42),
            &download_error,
        );

        assert!(error.contains("512 MiB"), "{error}");
        assert!(!error.contains("Retry"), "{error}");
    }

    #[test]
    fn revision_artifact_locked_replay_without_head_sha_rejects_sha256_mismatch() {
        let user_dirs = carina_core::TestUserDirs::new();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"locked provider"),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Normal,
            || -> Result<Vec<WorkflowRunId>, String> { panic!("locked replay must not list runs") },
            |_| panic!("locked replay must not fetch run artifacts"),
            |_| Ok(None),
            |_| Ok(artifact_zip(&[("provider.wasm", b"changed provider")])),
        )
        .unwrap();
        let project = tempfile::tempdir().unwrap();
        let source = test_source();
        let destination = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let staged = stage_selected_artifact(&install_lock, &destination, &selected).unwrap();
        let error = publish_revision_download(staged, pin)
            .expect_err("locked replay must be hash checked at publish time");

        assert!(
            error.contains("does not match the sha256 pinned"),
            "{error}"
        );
        assert!(!destination.as_path().exists());
    }

    #[test]
    fn revision_artifact_upgrade_reselects_instead_of_replaying_pin() {
        let user_dirs = carina_core::TestUserDirs::new();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"new provider"),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &test_source(), &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &test_source().source_key(),
            "main",
            &test_sha(),
            "aws",
        );
        let listed_runs = Cell::new(false);

        let selected = resolve_revision_artifact(
            &pin,
            RevisionArtifactLocation::new(
                &test_source(),
                &test_sha(),
                &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
            ),
            LockMode::Upgrade,
            || {
                listed_runs.set(true);
                Ok(vec![workflow_run_id(100)])
            },
            |_| Ok(vec![artifact("new-build", 99, false)]),
            |_| panic!("upgrade selection must not inspect locked artifact metadata"),
            |artifact_id| {
                assert_eq!(artifact_id.get(), 99);
                Ok(artifact_zip(&[("provider.wasm", b"new provider")]))
            },
        )
        .unwrap();

        assert!(listed_runs.get());
        assert_eq!(selected.artifact_id().get(), 99);
        assert_eq!(selected.wasm_bytes(), b"new provider");

        let project = tempfile::tempdir().unwrap();
        let source = test_source();
        let destination = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let staged = stage_selected_artifact(&install_lock, &destination, &selected).unwrap();
        assert!(matches!(
            publish_revision_download(staged, pin).unwrap(),
            DownloadedArtifact::Verified { .. }
        ));
    }

    #[test]
    fn revision_artifact_same_sha_upgrade_rejects_changed_content() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let source = test_source();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"old provider"),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let pin = lookup_revision_artifact_pin(
            &lock_file,
            &source.source_key(),
            "main",
            &test_sha(),
            "aws",
        );
        let selected = select_artifact_from_runs(
            &[workflow_run_id(100)],
            &source,
            &test_sha(),
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            RevisionArtifactPinState::Pinned,
            |_| Ok(vec![artifact("rebuilt", 99, false)]),
            |_| Ok(artifact_zip(&[("provider.wasm", b"changed provider")])),
        )
        .unwrap();
        let destination = cache_path_revision(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            &source,
            &test_sha(),
        );
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let staged = stage_selected_artifact(&install_lock, &destination, &selected).unwrap();

        let error = publish_revision_download(staged, pin)
            .expect_err("an unchanged commit must retain its locked content hash");

        assert!(
            error.contains("artifact for an unchanged commit changed"),
            "{error}"
        );
        assert!(!destination.as_path().exists());
    }

    #[test]
    fn upgrade_same_sha_rejects_changed_content_through_revision_resolver() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"old provider"),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let error = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Upgrade,
            RevisionGithubOps {
                resolve_ref: || Ok(test_sha()),
                list_runs: |_: CommitSha| Ok(vec![workflow_run_id(7)]),
                list_artifacts: |_| Ok(vec![artifact("rebuilt", 99, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |_| {
                    Ok(artifact_zip(&[(
                        "provider.wasm",
                        b"changed provider" as &[u8],
                    )]))
                },
            },
        )
        .expect_err("an unchanged commit must retain its locked content hash");

        assert!(
            error.contains("artifact for an unchanged commit changed"),
            "{error}"
        );
        assert!(
            !cache_path_revision(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                &source,
                &test_sha()
            )
            .exists()
        );
    }

    #[test]
    fn normal_and_upgrade_unchanged_revision_mismatches_have_the_same_remedy() {
        let user_dirs = carina_core::TestUserDirs::new();
        for mode in [LockMode::Normal, LockMode::Upgrade] {
            let project = tempfile::tempdir().unwrap();
            let global = user_dirs.plugin_cache_dir();
            std::fs::create_dir_all(global).unwrap();
            let source = test_source();
            let mut lock_file = crate::provider_resolver::LockFile::default();
            lock_file.upsert(LockEntry {
                name: "aws".into(),
                kind: crate::provider_resolver::LockEntryKind::Revision {
                    source: test_github_source(TEST_SOURCE),
                    revision: "main".into(),
                    resolved_sha: test_sha(),
                    artifact_id: test_artifact_id(42),
                },
                sha256: sha256_bytes(b"old provider"),
                registry: None,
            });
            record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
            let install_lock = ProviderInstallLock::acquire(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
            )
            .unwrap();
            let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

            let error = resolve_provider_by_revision_with(
                &user_dirs,
                &mut guarded,
                &source,
                "main",
                "aws",
                mode,
                RevisionGithubOps {
                    resolve_ref: || Ok(test_sha()),
                    list_runs: |_: CommitSha| Ok(vec![workflow_run_id(7)]),
                    list_artifacts: |_| Ok(vec![artifact("rebuilt", 99, false)]),
                    artifact_head_sha: |_| Ok(Some(test_sha())),
                    download_artifact: |artifact_id: ArtifactId| match artifact_id.get() {
                        42 => Err(ArtifactDownloadError::missing_or_gone(404)),
                        99 => Ok(artifact_zip(&[(
                            "provider.wasm",
                            b"changed provider" as &[u8],
                        )])),
                        other => panic!("unexpected artifact {other}"),
                    },
                },
            )
            .expect_err("an unchanged commit must retain its locked content hash");
            let remedy = revision_artifact_replacement_remedy(
                &carina_core::paths::DisplayPath::new(project.path()).unwrap(),
            );

            assert!(error.ends_with(&remedy), "{mode:?}: {error}");
            assert!(!error.contains("refusing to replace"), "{mode:?}: {error}");
        }
    }

    #[test]
    fn upgrade_renamed_revision_at_same_sha_rejects_changed_content() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"old provider"),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let error = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "v1.2.3",
            "aws",
            LockMode::Upgrade,
            RevisionGithubOps {
                resolve_ref: || Ok(test_sha()),
                list_runs: |_: CommitSha| Ok(vec![workflow_run_id(7)]),
                list_artifacts: |_| Ok(vec![artifact("rebuilt", 99, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |_| {
                    Ok(artifact_zip(&[(
                        "provider.wasm",
                        b"changed provider" as &[u8],
                    )]))
                },
            },
        )
        .expect_err("renaming a ref must not discard the commit's content pin");

        assert!(
            error.contains("artifact for an unchanged commit changed"),
            "{error}"
        );
        assert!(
            !cache_path_revision(
                &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
                &source,
                &test_sha()
            )
            .exists()
        );
    }

    #[test]
    fn upgrade_renamed_revision_at_same_sha_records_new_revision_when_content_matches() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let wasm = b"locked provider";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(wasm),
            registry: None,
        });
        record_revision_lock_trust(&user_dirs, &lock_file, &source, &test_sha());
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let (installed, resolved_sha) = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "v1.2.3",
            "aws",
            LockMode::Upgrade,
            RevisionGithubOps {
                resolve_ref: || Ok(test_sha()),
                list_runs: |_: CommitSha| Ok(vec![workflow_run_id(7)]),
                list_artifacts: |_| Ok(vec![artifact("rebuilt", 99, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |_| Ok(artifact_zip(&[("provider.wasm", wasm)])),
            },
        )
        .unwrap();

        assert_eq!(resolved_sha, test_sha());
        assert_eq!(std::fs::read(installed.path().as_path()).unwrap(), wasm);
        let entry = guarded
            .find_by_source_key_and_sha(&source.source_key(), &test_sha())
            .unwrap();
        assert_eq!(entry.sha256, sha256_bytes(wasm));
        assert!(matches!(
            &entry.kind,
            crate::provider_resolver::LockEntryKind::Revision { source: _,
                revision,
                resolved_sha,
                artifact_id,
            } if revision == "v1.2.3"
                && resolved_sha == &test_sha()
                && artifact_id.get() == 99
        ));
    }

    #[test]
    fn upgrade_moved_sha_reselects_and_records_new_content() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let moved_sha = commit_sha(OTHER_SHA);
        let moved_wasm = b"provider from moved commit";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"old provider"),
            registry: None,
        });
        let install_lock = ProviderInstallLock::acquire(
            &carina_core::paths::ResolvedPath::new(project.path()).unwrap(),
        )
        .unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let (installed, resolved_sha) = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Upgrade,
            RevisionGithubOps {
                resolve_ref: || Ok(moved_sha.clone()),
                list_runs: |sha: CommitSha| {
                    assert_eq!(sha, moved_sha);
                    Ok(vec![workflow_run_id(7)])
                },
                list_artifacts: |_| Ok(vec![artifact("moved-build", 99, false)]),
                artifact_head_sha: |_| Ok(Some(test_sha())),
                download_artifact: |_| Ok(artifact_zip(&[("provider.wasm", moved_wasm)])),
            },
        )
        .unwrap();

        assert_eq!(resolved_sha, moved_sha);
        assert_eq!(
            std::fs::read(installed.path().as_path()).unwrap(),
            moved_wasm
        );
        let entry = guarded
            .find_by_source_key_and_sha(&source.source_key(), &moved_sha)
            .unwrap();
        assert_eq!(entry.sha256, sha256_bytes(moved_wasm));
        assert!(matches!(
            &entry.kind,
            crate::provider_resolver::LockEntryKind::Revision { source: _,
                revision,
                resolved_sha,
                artifact_id,
            } if revision == "main"
                && resolved_sha == &moved_sha
                && artifact_id.get() == 99
        ));
    }

    #[test]
    fn upgrade_moved_sha_expiry_advises_upgrade_and_following_it_locks_the_new_commit() {
        let user_dirs = carina_core::TestUserDirs::new();
        let project = tempfile::tempdir().unwrap();
        let global = user_dirs.plugin_cache_dir();
        std::fs::create_dir_all(global).unwrap();
        let source = test_source();
        let moved_sha = commit_sha(OTHER_SHA);
        let moved_wasm = b"provider from moved commit";
        let mut lock_file = crate::provider_resolver::LockFile::default();
        lock_file.upsert(LockEntry {
            name: "aws".into(),
            kind: crate::provider_resolver::LockEntryKind::Revision {
                source: test_github_source(TEST_SOURCE),
                revision: "main".into(),
                resolved_sha: test_sha(),
                artifact_id: test_artifact_id(42),
            },
            sha256: sha256_bytes(b"old provider"),
            registry: None,
        });
        let project_dir = ResolvedPath::new(project.path()).unwrap();
        let install_lock = ProviderInstallLock::acquire(&project_dir).unwrap();
        let mut guarded = install_lock.guard_lock_file_for_test(lock_file);

        let error = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Upgrade,
            RevisionGithubOps {
                resolve_ref: || Ok(moved_sha.clone()),
                list_runs: |sha: CommitSha| {
                    assert_eq!(sha, moved_sha);
                    Ok(vec![workflow_run_id(7)])
                },
                list_artifacts: |_| Ok(vec![artifact("build-b", 98, true)]),
                artifact_head_sha: |_| {
                    panic!("moved-commit selection must not inspect locked artifact metadata")
                },
                download_artifact: |_| -> Result<Vec<u8>, ArtifactDownloadError> {
                    panic!("expired artifacts must not be downloaded")
                },
            },
        )
        .expect_err("all artifacts for the moved commit have expired");

        let upgrade = ProjectCommand::for_display_path("init --upgrade", project_dir.display());
        assert_eq!(
            error,
            format!(
                "All artifacts in successful workflow runs for {source}@{moved_sha} have expired: build-b. Re-run CI for this commit or push a new commit (or point `revision` at one). After that, run `{upgrade}` again."
            )
        );
        assert!(!error.contains("Then run `carina init"), "{error}");
        let entry = guarded.find_by_source_key(&source.source_key()).unwrap();
        assert_eq!(entry.sha256, sha256_bytes(b"old provider"));
        assert!(matches!(
            &entry.kind,
            crate::provider_resolver::LockEntryKind::Revision {
                revision,
                resolved_sha,
                artifact_id,
                ..
            } if revision == "main"
                && resolved_sha == &test_sha()
                && artifact_id.get() == 42
        ));
        assert!(
            guarded
                .find_by_source_key_and_sha(&source.source_key(), &moved_sha)
                .is_none()
        );

        let (installed, resolved_sha) = resolve_provider_by_revision_with(
            &user_dirs,
            &mut guarded,
            &source,
            "main",
            "aws",
            LockMode::Upgrade,
            RevisionGithubOps {
                resolve_ref: || Ok(moved_sha.clone()),
                list_runs: |sha: CommitSha| {
                    assert_eq!(sha, moved_sha);
                    Ok(vec![workflow_run_id(7)])
                },
                list_artifacts: |_| Ok(vec![artifact("rebuilt-b", 99, false)]),
                artifact_head_sha: |_| {
                    panic!("moved-commit selection must not inspect locked artifact metadata")
                },
                download_artifact: |_| Ok(artifact_zip(&[("provider.wasm", moved_wasm)])),
            },
        )
        .expect("following the upgrade advice must install the rebuilt moved commit");

        assert_eq!(resolved_sha, moved_sha);
        assert_eq!(
            std::fs::read(installed.path().as_path()).unwrap(),
            moved_wasm
        );
        let entry = guarded.find_by_source_key(&source.source_key()).unwrap();
        assert_eq!(entry.sha256, sha256_bytes(moved_wasm));
        assert!(matches!(
            &entry.kind,
            crate::provider_resolver::LockEntryKind::Revision {
                revision,
                resolved_sha,
                artifact_id,
                ..
            } if revision == "main"
                && resolved_sha == &moved_sha
                && artifact_id.get() == 99
        ));
    }

    #[test]
    fn test_artifact_deserialize() {
        // Sanity check the serde mapping against a realistic GitHub payload.
        let json = r#"{
            "artifacts": [
                {"id": 12345, "name": "carina-provider-aws.wasm", "expired": false,
                 "node_id": "ignored", "size_in_bytes": 1024}
            ]
        }"#;
        let url = "https://api.github.com/repos/carina-rs/carina-provider-aws/actions/runs/7/artifacts?per_page=100";
        let http = FixtureGithubHttp::default().json(url, json);
        let api = GithubApi::new(&http, Some("token"));
        let repo = RepoSlug::try_from(&test_source()).unwrap();
        let parsed = api.run_artifacts(&repo, workflow_run_id(7)).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id.get(), 12345);
        assert_eq!(parsed[0].name, "carina-provider-aws.wasm");
        assert!(!parsed[0].expired);
        assert_eq!(parsed[0].size_in_bytes, Some(1024));
    }
}
