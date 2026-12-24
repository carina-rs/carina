//! S3 backend for state storage

use async_trait::async_trait;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::retry::RetryConfig;
use aws_sdk_s3::config::timeout::TimeoutConfig;

#[cfg(test)]
pub(super) static S3_CONSTRUCTIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
use aws_sdk_s3::error::ProvideErrorMetadata;
use aws_sdk_s3::operation::head_bucket::HeadBucketError;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{PublicAccessBlockConfiguration, ServerSideEncryption};
use carina_core::shutdown::CleanupBudget;

use std::sync::Mutex;
use std::time::Duration;
use thiserror::Error;

use crate::backend::{BackendError, BackendResult, RawState, StateBackend, StorageReadiness};
use crate::backend_config::S3BackendSettings;
use crate::lock::LockInfo;
use crate::state::{self, StateFile};

/// Structured context attached to a [`BackendError::Storage`].
///
/// Each AWS SDK call site populates `operation` (e.g. `"s3.HeadObject"`)
/// and the relevant resource fields (`bucket`, `key`). The
/// `status` / `code` / `aws_message` / `request_id` quartet carries
/// the SDK response metadata that the renderer surfaces as labeled
/// lines (carina#3235); `source` keeps the underlying SDK error so
/// transport-level diagnostics (DNS, TLS, timeout) still reach the
/// operator via a `cause:` line when no HTTP response was received.
#[derive(Debug)]
pub struct AwsError {
    /// Service-qualified API operation, e.g. `"s3.HeadObject"`,
    /// `"s3.GetObject"`. Always present; chosen by the call site.
    pub operation: &'static str,
    /// S3 bucket the call targeted, when applicable.
    pub bucket: Option<String>,
    /// S3 object key the call targeted, when applicable.
    pub key: Option<String>,
    /// HTTP status code extracted from the SDK error's raw response.
    pub status: Option<u16>,
    /// AWS error code (e.g. `"AccessDenied"`, `"NoSuchBucket"`) from
    /// `ErrorMetadata::code`. Distinct from `status` — multiple codes
    /// can share a status (HTTP 403 covers `AccessDenied`,
    /// `InvalidAccessKeyId`, `SignatureDoesNotMatch`, …) and the code
    /// is what makes the diagnosis actionable.
    pub code: Option<String>,
    /// AWS error message extracted from `ErrorMetadata::message` —
    /// the human-readable body the operator needs ("User: arn:aws:…
    /// is not authorized to perform: …"). Field name avoids
    /// collision with the outer `BackendError` message context.
    pub aws_message: Option<String>,
    /// AWS request id (`x-amzn-RequestId`) — what operators paste
    /// into support tickets and what the server-side log search
    /// keys off.
    pub request_id: Option<String>,
    /// S3 extended request id (`x-amz-id-2`). S3-specific second id
    /// that AWS Support routinely asks for alongside the primary
    /// `request_id`; carina-rs/carina#3235 names it explicitly as an
    /// acceptance criterion. Empty for non-S3 services that don't
    /// return the header.
    pub extended_request_id: Option<String>,
    /// The underlying SDK error chain. Kept even when the structured
    /// fields above are populated, so the renderer can append a
    /// `cause:` line that preserves transport-level diagnostics
    /// (DNS / TLS / timeouts) when no HTTP response landed.
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

impl AwsError {
    /// Build a new structured AWS error. Use the `bucket`/`key`
    /// builders to attach resource context and the
    /// `with_status` / `with_code` / `with_aws_message` /
    /// `with_request_id` / `with_extended_request_id` builders (or
    /// [`Self::from_sdk_error`]) to attach the SDK response metadata
    /// that the renderer surfaces as labeled lines.
    pub fn new(
        operation: &'static str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            operation,
            bucket: None,
            key: None,
            status: None,
            code: None,
            aws_message: None,
            request_id: None,
            extended_request_id: None,
            source: Box::new(source),
        }
    }

    /// Extract `status` / `code` / `aws_message` / `request_id` /
    /// `extended_request_id` from an AWS SDK error and attach them
    /// to a fresh `AwsError`. The SDK error itself is preserved in
    /// `source` so transport-level failures (which don't populate
    /// the structured fields because no HTTP response landed) still
    /// surface via the `cause:` line.
    pub fn from_sdk_error<E>(operation: &'static str, err: aws_sdk_s3::error::SdkError<E>) -> Self
    where
        E: std::error::Error + Send + Sync + aws_sdk_s3::error::ProvideErrorMetadata + 'static,
        aws_sdk_s3::error::SdkError<E>:
            aws_sdk_s3::operation::RequestId + aws_sdk_s3::operation::RequestIdExt,
    {
        use aws_sdk_s3::error::ProvideErrorMetadata;
        use aws_sdk_s3::operation::{RequestId, RequestIdExt};
        let status = err.raw_response().map(|r| r.status().as_u16());
        let code = err.code().map(str::to_owned);
        let aws_message = err.message().map(str::to_owned);
        // `request_id` is exposed via `RequestId::request_id()`
        // when the SDK provides it; fall back to extracting it from
        // `ErrorMetadata::extra("aws_request_id")` otherwise.
        let request_id = err
            .request_id()
            .map(str::to_owned)
            .or_else(|| err.meta().extra("aws_request_id").map(str::to_owned));
        // S3 second-id (carina-rs/carina#3235); AWS Support asks for
        // both ids together. Non-S3 SDK error variants don't
        // implement `ExtendedRequestId`, but every S3 op error does
        // (see aws-sdk-s3's per-op `error_meta.rs`).
        let extended_request_id = err.extended_request_id().map(str::to_owned);
        let mut error = Self::new(operation, err);
        if let Some(status) = status {
            error = error.with_status(status);
        }
        if let Some(code) = code {
            error = error.with_code(code);
        }
        if let Some(message) = aws_message {
            error = error.with_aws_message(message);
        }
        if let Some(request_id) = request_id {
            error = error.with_request_id(request_id);
        }
        if let Some(extended_request_id) = extended_request_id {
            error = error.with_extended_request_id(extended_request_id);
        }
        error
    }

    pub fn bucket(mut self, bucket: impl Into<String>) -> Self {
        self.bucket = Some(bucket.into());
        self
    }

    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn with_aws_message(mut self, msg: impl Into<String>) -> Self {
        self.aws_message = Some(msg.into());
        self
    }

    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }

    pub fn with_extended_request_id(mut self, ext: impl Into<String>) -> Self {
        self.extended_request_id = Some(ext.into());
        self
    }

    /// Returns `true` when at least one structured *response* field
    /// (`status` / `code` / `aws_message` / `request_id` /
    /// `extended_request_id`) is set — gates the renderer's
    /// multi-line labeled output. When none are set, the renderer
    /// falls back to walking the SDK source chain so transport-level
    /// diagnostics still surface.
    ///
    /// Note: `bucket` / `key` always render when set, in both
    /// branches — they're operational context, not response shape.
    fn has_structured_response_fields(&self) -> bool {
        self.status.is_some()
            || self.code.is_some()
            || self.aws_message.is_some()
            || self.request_id.is_some()
            || self.extended_request_id.is_some()
    }
}

impl std::fmt::Display for AwsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&aws_err_display(self))
    }
}

// Display already renders the full SDK cause chain in its `cause:` line.
// carina-cli walks Error::source(), so exposing the SDK error here would
// print those causes twice. The typed SDK error remains in the source field.
impl std::error::Error for AwsError {}

impl From<AwsError> for BackendError {
    fn from(error: AwsError) -> Self {
        Self::Storage(Box::new(error))
    }
}

/// Render an [`AwsError`] as a multi-line, labeled message that
/// surfaces the structured response fields (`status`, `code`,
/// `message`, `request_id`, `extended_request_id`) and the
/// bucket/key context — replacing the legacy `cause[N]: …` chain
/// (the depth-numbered per-level lines) that buried the actionable
/// parts behind SDK-internal scaffolding. carina#3235.
///
/// When the structured response fields are absent (transport-level
/// failures: DNS, TLS handshake, network timeout — no HTTP response
/// landed), falls back to a single `cause:` labeled line that joins
/// the full source chain with `: ` — same render shape as the
/// structured branch's appended cause, just without the labeled
/// HTTP-response fields above it. A multi-level wrapping that used
/// to render as `cause[0]: foo\n  cause[1]: bar` now renders as
/// `cause: foo: bar`; the information is preserved, only the
/// per-level line break is gone.
///
/// When BOTH structured fields AND a cause chain are populated, the
/// cause chain is appended as a single `cause:` labeled line at the
/// bottom so transport-level diagnostics aren't lost — same shape as
/// carina-core's renderer (carina#3242 design D5).
fn aws_err_display(err: &AwsError) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "AWS error");
    let _ = writeln!(out, "  operation: {}", err.operation);
    if let Some(bucket) = &err.bucket {
        let _ = writeln!(out, "  bucket: {bucket}");
    }
    if let Some(key) = &err.key {
        let _ = writeln!(out, "  key: {key}");
    }

    if err.has_structured_response_fields() {
        match (err.status, err.code.as_deref()) {
            (Some(s), Some(c)) => {
                let _ = writeln!(out, "  status: {s} {c}");
            }
            (Some(s), None) => {
                let _ = writeln!(out, "  status: {s}");
            }
            (None, Some(c)) => {
                let _ = writeln!(out, "  code: {c}");
            }
            (None, None) => {}
        }
        if let Some(msg) = &err.aws_message {
            let _ = writeln!(out, "  message: {msg}");
        }
        if let Some(id) = &err.request_id {
            let _ = writeln!(out, "  request_id: {id}");
        }
        if let Some(ext) = &err.extended_request_id {
            let _ = writeln!(out, "  extended_request_id: {ext}");
        }
    }

    // `cause:` line is the same in both branches — it preserves
    // transport-level diagnostics that the structured HTTP-response
    // fields can't capture (DNS / TLS / timeouts have no HTTP
    // response) and serves as the only diagnostic in the fallback
    // branch.
    write_cause_line(&mut out, err.source.as_ref());

    // Drop the trailing newline so the formatter ("Error: {}") does
    // not emit a blank line at the very end.
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Append a `cause: A: B: C` labeled line that walks the entire
/// `source()` chain. Extracted from `aws_err_display` so the
/// structured branch and the fallback branch can share the same
/// chain-walk shape and stay in sync (review round 1).
fn write_cause_line(out: &mut String, source: &(dyn std::error::Error + 'static)) {
    use std::fmt::Write;
    let _ = write!(out, "  cause: ");
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(source);
    let mut first = true;
    while let Some(error) = current {
        if first {
            let _ = write!(out, "{error}");
            first = false;
        } else {
            let _ = write!(out, ": {error}");
        }
        current = error.source();
    }
    out.push('\n');
}

const REGION_UNRESOLVED_MESSAGE: &str = "S3 backend has no region: set `region` in the backend block, or configure AWS_REGION / a profile region";

// GitHub Actions cancellation is SIGINT -> 7.5s -> SIGTERM -> 2.5s ->
// SIGKILL. Cleanup has a 2s hard deadline and a 1s state-flush budget. A
// full-state read resolves the ETag cache to either present or absent, so the
// steady-state locked flush performs lock GET + lock PUT + state PUT: 3 *
// 300ms = 900ms.
// This also holds for a known-absent first state, whose PUT uses If-None-Match
// directly. Lock release performs GET + DELETE, so all five calls take at most
// 1.5s and leave 500ms for scheduling and serialization. A conflict is an
// expected cleanup case when an aborted checkpoint PUT commits after the final
// flush starts: lock GET + lock PUT + state PUT (412) + HEAD + lock GET + state
// PUT is 6 * 300ms = 1.8s, beyond the 1s state-flush budget. Cleanup may abandon
// that retry, but the late checkpoint that caused the conflict is already
// durable, and every later state PUT remains conditional. Normal operations
// retain SDK retries.
const STATE_WRITE_MAX_ATTEMPTS: usize = 5;

const CLEANUP_REQUEST_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Clone, Copy)]
enum CleanupRequest {
    ReadLock,
    HeadState,
    WriteLock,
    WriteState,
    DeleteLock,
}
impl CleanupRequest {
    fn timeout_error(self) -> BackendError {
        let operation = match self {
            Self::ReadLock => "s3.GetObject",
            Self::HeadState => "s3.HeadObject",
            Self::WriteLock | Self::WriteState => "s3.PutObject",
            Self::DeleteLock => "s3.DeleteObject",
        };
        let error = BackendError::Io(format!(
            "Cancellation cleanup {operation} timed out after {}ms",
            CLEANUP_REQUEST_TIMEOUT.as_millis()
        ));
        match self {
            Self::WriteState => BackendError::UnconfirmedStateSave {
                error: Box::new(error),
            },
            Self::ReadLock | Self::HeadState | Self::WriteLock | Self::DeleteLock => error,
        }
    }
}

fn state_put_error(
    error: aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::put_object::PutObjectError>,
    settings: &S3BackendSettings,
) -> BackendError {
    use aws_sdk_s3::error::SdkError;
    let outcome = match &error {
        SdkError::ServiceError(context)
            if context.raw().status().is_server_error()
                || context.raw().status().as_u16() == 429
                || context.err().code() == Some("SlowDown") =>
        {
            crate::SaveFailureKind::Unconfirmed
        }
        SdkError::ConstructionFailure(_) | SdkError::ServiceError(_) => {
            crate::SaveFailureKind::Failed
        }
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => {
            crate::SaveFailureKind::Unconfirmed
        }
        // SdkError is non-exhaustive. A new transport failure cannot prove
        // that the service did not accept the PUT.
        _ => crate::SaveFailureKind::Unconfirmed,
    };
    let error = BackendError::from(
        AwsError::from_sdk_error("s3.PutObject", error)
            .bucket(settings.bucket())
            .key(settings.key()),
    );
    match outcome {
        crate::SaveFailureKind::Unconfirmed => BackendError::UnconfirmedStateSave {
            error: Box::new(error),
        },
        crate::SaveFailureKind::Failed => error,
    }
}

fn cleanup_operation_config() -> aws_sdk_s3::config::Builder {
    let timeout = CLEANUP_REQUEST_TIMEOUT;
    aws_sdk_s3::Config::builder()
        .retry_config(RetryConfig::standard().with_max_attempts(1))
        .timeout_config(
            TimeoutConfig::builder()
                .operation_timeout(timeout)
                .operation_attempt_timeout(timeout)
                .build(),
        )
}

/// The structured per-object failure returned by a successful DeleteObjects call.
#[derive(Debug, Error)]
#[error("Failed to delete object version ({})", .0.code().unwrap_or("Unknown"))]
struct ObjectVersionDeleteError(aws_sdk_s3::types::Error);

#[cfg(test)]
impl crate::BucketDeleteBackendSelection {
    pub(crate) async fn empty_and_delete_with_client(
        &self,
        client: Client,
        region: String,
    ) -> BackendResult<()> {
        S3Backend::from_client(client, self.settings(), region)
            .empty_and_delete()
            .await
    }
}

/// S3-based state backend
pub struct S3Backend {
    /// S3 client
    client: Client,
    /// AWS region
    region: String,
    /// Admitted storage settings, including the auto-create policy.
    settings: S3BackendSettings,
    /// Best-known state of the state object's ETag. Successful full-state reads
    /// (including a 404) and writes resolve this cache so the steady-state
    /// conditional write needs only one PUT. Exports-only reads deliberately do
    /// not change it. A stale value is safe: S3 rejects it and the writer
    /// refreshes via HEAD.
    state_etag: Mutex<CachedStateEtag>,
}

/// Metadata for S3 bootstrap, with no storage-creation authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3BootstrapInfo {
    settings: S3BackendSettings,
}

impl S3BootstrapInfo {
    pub fn settings(&self) -> &S3BackendSettings {
        &self.settings
    }
}

/// Missing S3 storage whose backend policy permits automatic creation.
pub struct S3Bootstrap {
    client: Client,
    region: String,
    info: S3BootstrapInfo,
}

impl std::fmt::Debug for S3Bootstrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Bootstrap")
            .field("info", &self.info)
            .finish()
    }
}

/// Authority to create S3 storage, issued only when auto-create is enabled.
#[derive(Debug)]
pub struct S3AutoCreate {
    bootstrap: S3Bootstrap,
}

/// The backend policy forbids automatic creation of its missing S3 bucket.
#[derive(Debug, PartialEq, Eq, Error)]
#[error(
    "Backend bucket {bucket} not found and auto_create is disabled. Create the bucket, or set auto_create = true in the backend block."
)]
pub struct S3AutoCreateDisabled {
    bucket: String,
}

impl S3AutoCreateDisabled {
    fn new(settings: &S3BackendSettings) -> Self {
        let bucket = carina_core::parser::display_string_literal(settings.bucket());
        Self { bucket }
    }
}

impl S3Bootstrap {
    fn new(backend: &S3Backend) -> Self {
        Self {
            client: backend.client.clone(),
            region: backend.region.clone(),
            info: S3BootstrapInfo {
                settings: backend.settings.clone(),
            },
        }
    }

    pub fn info(&self) -> &S3BootstrapInfo {
        &self.info
    }

    pub(crate) fn into_info(self) -> S3BootstrapInfo {
        self.info
    }

    /// Consume bootstrap metadata to authorize automatic bucket creation.
    pub fn auto_create(self) -> S3AutoCreate {
        S3AutoCreate { bootstrap: self }
    }
}

impl S3AutoCreate {
    /// Consume the capability to create the bucket and block public access.
    pub async fn create(
        self,
        _section: &carina_core::shutdown::CleanupSection,
    ) -> BackendResult<()> {
        let S3Bootstrap {
            client,
            region,
            info,
        } = self.bootstrap;
        let bucket = info.settings.bucket();
        // Create bucket with location constraint if not us-east-1
        let mut create_request = client.create_bucket().bucket(bucket);

        if region != "us-east-1" {
            use aws_sdk_s3::types::{BucketLocationConstraint, CreateBucketConfiguration};

            let constraint = BucketLocationConstraint::from(region.as_str());
            let config = CreateBucketConfiguration::builder()
                .location_constraint(constraint)
                .build();
            create_request = create_request.create_bucket_configuration(config);
        }

        create_request.send().await.map_err(|e| {
            BackendError::from(AwsError::from_sdk_error("s3.CreateBucket", e).bucket(bucket))
        })?;

        // Block public access
        let public_access_block = PublicAccessBlockConfiguration::builder()
            .block_public_acls(true)
            .block_public_policy(true)
            .ignore_public_acls(true)
            .restrict_public_buckets(true)
            .build();

        client
            .put_public_access_block()
            .bucket(bucket)
            .public_access_block_configuration(public_access_block)
            .send()
            .await
            .map_err(|e| {
                BackendError::from(
                    AwsError::from_sdk_error("s3.PutPublicAccessBlock", e).bucket(bucket),
                )
            })?;

        Ok(())
    }
}

#[derive(Clone)]
enum CachedStateEtag {
    Unknown,
    Absent,
    Etag(String),
}

#[derive(Clone, Copy)]
enum StateWriteOperation {
    Normal,
    Cleanup,
}

#[derive(Clone, Copy)]
enum StateWriteLock<'a> {
    Unlocked,
    Locked(&'a LockInfo),
}

enum StatePutOutcome {
    Written(String),
    Conflict,
}

impl S3Backend {
    /// Create a new S3Backend from configuration.
    ///
    /// The `region` attribute is optional. When omitted, the region is
    /// resolved through the AWS SDK's standard chain (env vars, shared config
    /// profile, etc.). If neither the backend block nor the SDK chain yields
    /// a region, configuration fails — the backend never silently picks a
    /// default endpoint. The S3 SDK transparently follows cross-region
    /// redirects, so any region from the chain reaches buckets in other
    /// regions.
    pub(crate) async fn from_config(config: &S3BackendSettings) -> BackendResult<Self> {
        #[cfg(test)]
        S3_CONSTRUCTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let sdk_region = sdk_chain_region().await;
        let region = resolve_region(config.region(), sdk_region.as_deref())?;
        let client = build_s3_client(&region).await;
        Ok(Self::from_client(client, config, region))
    }

    /// URL origin retains encryption and forbids automatic bucket creation.
    /// The URL's candidate enters the same declared-settings admission path.
    pub(crate) async fn from_url_parts(bucket: String, key: String) -> BackendResult<Self> {
        #[cfg(test)]
        S3_CONSTRUCTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let settings = S3BackendSettings::from_url_parts(bucket, key)?;
        Self::from_config(&settings).await
    }

    /// Inject an SDK client while retaining declaration-owned configuration.
    /// Tests supply an in-process client; production resolves the SDK region
    /// chain above.
    pub(crate) fn from_client(client: Client, config: &S3BackendSettings, region: String) -> Self {
        Self {
            client,
            region,
            settings: config.clone(),
            state_etag: Mutex::new(CachedStateEtag::Unknown),
        }
    }

    /// Remove every object version and delete marker before deleting storage.
    pub(crate) async fn empty_and_delete(&self) -> BackendResult<()> {
        use aws_sdk_s3::types::{Delete, ObjectIdentifier};

        let bucket = self.settings.bucket();
        loop {
            let page = self
                .client
                .list_object_versions()
                .bucket(bucket)
                .max_keys(1000)
                .send()
                .await
                .map_err(|error| {
                    BackendError::from(
                        AwsError::from_sdk_error("s3.ListObjectVersions", error).bucket(bucket),
                    )
                })?;
            let objects = page
                .versions()
                .iter()
                .map(|version| (version.key(), version.version_id()))
                .chain(
                    page.delete_markers()
                        .iter()
                        .map(|marker| (marker.key(), marker.version_id())),
                )
                .map(|(key, version)| {
                    ObjectIdentifier::builder()
                        .set_key(key.map(str::to_owned))
                        .set_version_id(version.map(str::to_owned))
                        .build()
                        .map_err(|error| {
                            BackendError::from(
                                AwsError::new("s3.DeleteObjects", error).bucket(bucket),
                            )
                        })
                })
                .collect::<BackendResult<Vec<_>>>()?;
            if objects.is_empty() {
                break;
            }
            for batch in objects.chunks(1000) {
                let delete = Delete::builder()
                    .set_objects(Some(batch.to_vec()))
                    .quiet(true)
                    .build()
                    .map_err(|error| {
                        BackendError::from(AwsError::new("s3.DeleteObjects", error).bucket(bucket))
                    })?;
                let output = self
                    .client
                    .delete_objects()
                    .bucket(bucket)
                    .delete(delete)
                    .send()
                    .await
                    .map_err(|error| {
                        BackendError::from(
                            AwsError::from_sdk_error("s3.DeleteObjects", error).bucket(bucket),
                        )
                    })?;
                if let Some(failure) = output.errors().first() {
                    let mut error = AwsError::new(
                        "s3.DeleteObjects",
                        ObjectVersionDeleteError(failure.clone()),
                    )
                    .bucket(bucket);
                    error.key = failure.key().map(str::to_owned);
                    error.code = failure.code().map(str::to_owned);
                    error.aws_message = failure.message().map(str::to_owned);
                    return Err(BackendError::from(error));
                }
            }
        }
        self.client
            .delete_bucket()
            .bucket(bucket)
            .send()
            .await
            .map_err(|error| {
                BackendError::from(
                    AwsError::from_sdk_error("s3.DeleteBucket", error).bucket(bucket),
                )
            })?;
        Ok(())
    }

    /// Get the lock file key (state key + ".lock")
    fn lock_key(&self) -> String {
        format!("{}.lock", self.settings.key())
    }

    /// Read the lock file from S3
    async fn read_lock_with_etag(&self) -> BackendResult<Option<(LockInfo, String)>> {
        let result = self
            .client
            .get_object()
            .bucket(self.settings.bucket())
            .key(self.lock_key())
            .send()
            .await;

        match result {
            Ok(output) => {
                let etag = output.e_tag().map(ToOwned::to_owned).ok_or_else(|| {
                    BackendError::Configuration(format!(
                        "Lock object {}/{} missing ETag",
                        self.settings.bucket(),
                        self.lock_key()
                    ))
                })?;
                let body = output
                    .body
                    .collect()
                    .await
                    .map_err(|e| BackendError::Io(e.to_string()))?;
                let bytes = body.into_bytes();
                let lock = LockInfo::from_json_slice(&bytes)
                    .map_err(|e| BackendError::Serialization(e.to_string()))?;
                Ok(Some((lock, etag)))
            }
            Err(err) => {
                // Check if it's a NoSuchKey error
                if is_not_found_error(&err) {
                    Ok(None)
                } else {
                    Err(BackendError::from(
                        AwsError::from_sdk_error("s3.GetObject", err)
                            .bucket(self.settings.bucket())
                            .key(self.lock_key()),
                    ))
                }
            }
        }
    }

    async fn read_lock(&self) -> BackendResult<Option<LockInfo>> {
        Ok(self.read_lock_with_etag().await?.map(|(lock, _)| lock))
    }

    async fn read_lock_with_etag_for_cleanup(&self) -> BackendResult<Option<(LockInfo, String)>> {
        self.with_cleanup_operation_timeout(CleanupRequest::ReadLock, async {
            let result = self
                .client
                .get_object()
                .bucket(self.settings.bucket())
                .key(self.lock_key())
                .customize()
                .config_override(cleanup_operation_config())
                .send()
                .await;

            match result {
                Ok(output) => {
                    let etag = output.e_tag().map(ToOwned::to_owned).ok_or_else(|| {
                        BackendError::Configuration(format!(
                            "Lock object {}/{} missing ETag",
                            self.settings.bucket(),
                            self.lock_key()
                        ))
                    })?;
                    let body = output
                        .body
                        .collect()
                        .await
                        .map_err(|e| BackendError::Io(e.to_string()))?;
                    let lock = LockInfo::from_json_slice(&body.into_bytes())
                        .map_err(|e| BackendError::Serialization(e.to_string()))?;
                    Ok(Some((lock, etag)))
                }
                Err(err) if is_not_found_error(&err) => Ok(None),
                Err(err) => Err(BackendError::from(
                    AwsError::from_sdk_error("s3.GetObject", err)
                        .bucket(self.settings.bucket())
                        .key(self.lock_key()),
                )),
            }
        })
        .await
    }

    async fn with_cleanup_operation_timeout<T>(
        &self,
        operation: CleanupRequest,
        future: impl std::future::Future<Output = BackendResult<T>>,
    ) -> BackendResult<T> {
        let timeout = CLEANUP_REQUEST_TIMEOUT;
        tokio::time::timeout(timeout, future)
            .await
            .map_err(|_| operation.timeout_error())?
    }

    fn lock_body(lock: &LockInfo) -> BackendResult<Vec<u8>> {
        carina_core::utils::pretty_with_newline_bytes(lock)
            .map_err(|e| BackendError::Serialization(e.to_string()))
    }

    fn state_body(state: &StateFile) -> BackendResult<Vec<u8>> {
        state
            .validate_unique_identities()
            .map_err(BackendError::InvalidState)?;
        carina_core::utils::pretty_with_newline_bytes(state)
            .map_err(|e| BackendError::Serialization(e.to_string()))
    }

    fn cached_state_etag(&self) -> CachedStateEtag {
        self.state_etag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set_cached_state_etag(&self, etag: CachedStateEtag) {
        *self
            .state_etag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = etag;
    }

    fn state_location(&self) -> String {
        format!(
            "s3://{}/{}",
            self.settings.bucket(),
            self.settings.key().trim_start_matches('/')
        )
    }

    async fn get_state_object(&self) -> BackendResult<Option<(Vec<u8>, Option<String>)>> {
        let result = self
            .client
            .get_object()
            .bucket(self.settings.bucket())
            .key(self.settings.key())
            .send()
            .await;

        match result {
            Ok(output) => {
                let etag = output.e_tag().map(ToOwned::to_owned);
                let body = output
                    .body
                    .collect()
                    .await
                    .map_err(|error| BackendError::Io(error.to_string()))?;
                Ok(Some((body.into_bytes().to_vec(), etag)))
            }
            Err(error) if is_not_found_error(&error) => Ok(None),
            Err(error) => Err(BackendError::from(
                AwsError::from_sdk_error("s3.GetObject", error)
                    .bucket(self.settings.bucket())
                    .key(self.settings.key()),
            )),
        }
    }

    async fn head_state_etag(
        &self,
        operation: StateWriteOperation,
    ) -> BackendResult<CachedStateEtag> {
        let read = async {
            let request = self
                .client
                .head_object()
                .bucket(self.settings.bucket())
                .key(self.settings.key());
            let result = match operation {
                StateWriteOperation::Normal => request.send().await,
                StateWriteOperation::Cleanup => {
                    request
                        .customize()
                        .config_override(cleanup_operation_config())
                        .send()
                        .await
                }
            };

            match result {
                Ok(output) => {
                    let etag = output.e_tag().map(ToOwned::to_owned).ok_or_else(|| {
                        BackendError::Configuration(format!(
                            "State object {}/{} missing ETag",
                            self.settings.bucket(),
                            self.settings.key()
                        ))
                    })?;
                    Ok(CachedStateEtag::Etag(etag))
                }
                Err(error) if is_not_found_error(&error) => Ok(CachedStateEtag::Absent),
                Err(error) => Err(BackendError::from(
                    AwsError::from_sdk_error("s3.HeadObject", error)
                        .bucket(self.settings.bucket())
                        .key(self.settings.key()),
                )),
            }
        };

        match operation {
            StateWriteOperation::Normal => read.await,
            StateWriteOperation::Cleanup => {
                self.with_cleanup_operation_timeout(CleanupRequest::HeadState, read)
                    .await
            }
        }
    }

    async fn put_state_conditionally(
        &self,
        body: Vec<u8>,
        current_etag: Option<&str>,
        operation: StateWriteOperation,
    ) -> BackendResult<StatePutOutcome> {
        let write = async {
            let mut request = self
                .client
                .put_object()
                .bucket(self.settings.bucket())
                .key(self.settings.key())
                .body(ByteStream::from(body))
                .content_type("application/json");

            if self.settings.encrypt() {
                request = request.server_side_encryption(ServerSideEncryption::Aes256);
            }
            request = match current_etag {
                Some(etag) => request.if_match(etag),
                None => request.if_none_match("*"),
            };

            let result = match operation {
                StateWriteOperation::Normal => request.send().await,
                StateWriteOperation::Cleanup => {
                    request
                        .customize()
                        .config_override(cleanup_operation_config())
                        .send()
                        .await
                }
            };
            match result {
                Ok(output) => output
                    .e_tag()
                    .map(ToOwned::to_owned)
                    .map(StatePutOutcome::Written)
                    .ok_or_else(|| {
                        BackendError::Configuration(format!(
                            "State object {}/{} PUT response missing ETag",
                            self.settings.bucket(),
                            self.settings.key()
                        ))
                    }),
                Err(error) if is_conditional_write_conflict(&error) => {
                    Ok(StatePutOutcome::Conflict)
                }
                Err(error) => Err(state_put_error(error, &self.settings)),
            }
        };

        match operation {
            StateWriteOperation::Normal => write.await,
            StateWriteOperation::Cleanup => {
                self.with_cleanup_operation_timeout(CleanupRequest::WriteState, write)
                    .await
            }
        }
    }

    async fn write_state_conditionally(
        &self,
        state: &StateFile,
        operation: StateWriteOperation,
        write_lock: StateWriteLock<'_>,
    ) -> BackendResult<crate::StateWritten> {
        let body = Self::state_body(state)?;
        let mut cached_etag = self.cached_state_etag();
        if matches!(cached_etag, CachedStateEtag::Unknown) {
            cached_etag = self.head_state_etag(operation).await?;
            self.set_cached_state_etag(cached_etag.clone());
        }

        // Dropping an AWS SDK future cannot prove that S3 did not already
        // accept its PUT. Compare-and-swap the object ETag so an abandoned
        // older request either commits first (and this live writer retries)
        // or fails its precondition after this newer write commits.
        for attempt in 1..=STATE_WRITE_MAX_ATTEMPTS {
            if attempt > 1
                && let StateWriteLock::Locked(lock) = write_lock
            {
                self.verify_state_write_lock(lock, operation).await?;
            }
            let current_etag = match &cached_etag {
                CachedStateEtag::Absent => None,
                CachedStateEtag::Etag(etag) => Some(etag.as_str()),
                CachedStateEtag::Unknown => {
                    unreachable!("unknown state ETag must be resolved before a conditional PUT")
                }
            };
            match self
                .put_state_conditionally(body.clone(), current_etag, operation)
                .await?
            {
                StatePutOutcome::Written(etag) => {
                    self.set_cached_state_etag(CachedStateEtag::Etag(etag));
                    return Ok(crate::StateWritten);
                }
                StatePutOutcome::Conflict if attempt < STATE_WRITE_MAX_ATTEMPTS => {
                    cached_etag = self.head_state_etag(operation).await?;
                    self.set_cached_state_etag(cached_etag.clone());
                }
                StatePutOutcome::Conflict => break,
            }
        }

        Err(BackendError::StateWriteConflict {
            attempts: STATE_WRITE_MAX_ATTEMPTS,
        })
    }

    async fn verify_state_write_lock(
        &self,
        lock: &LockInfo,
        operation: StateWriteOperation,
    ) -> BackendResult<()> {
        let existing_lock = match operation {
            StateWriteOperation::Normal => self.read_lock().await?,
            StateWriteOperation::Cleanup => self
                .read_lock_with_etag_for_cleanup()
                .await?
                .map(|(existing_lock, _)| existing_lock),
        };
        let Some(existing_lock) = existing_lock else {
            return Err(BackendError::LockNotHeld(
                "lock file no longer exists".to_string(),
            ));
        };

        if existing_lock.id() != lock.id() {
            return Err(BackendError::LockNotHeld(format!(
                "lock {} was replaced by {}",
                lock.id(),
                existing_lock.id()
            )));
        }

        Ok(())
    }

    async fn write_lock_if_absent(&self, lock: &LockInfo) -> BackendResult<bool> {
        self.write_lock(lock, Some("*"), None).await
    }

    async fn replace_lock_if_match(&self, lock: &LockInfo, etag: &str) -> BackendResult<bool> {
        self.write_lock(lock, None, Some(etag)).await
    }

    async fn replace_lock_if_match_for_cleanup(
        &self,
        lock: &LockInfo,
        etag: &str,
    ) -> BackendResult<bool> {
        let body = Self::lock_body(lock)?;
        self.with_cleanup_operation_timeout(CleanupRequest::WriteLock, async {
            let mut request = self
                .client
                .put_object()
                .bucket(self.settings.bucket())
                .key(self.lock_key())
                .body(ByteStream::from(body))
                .content_type("application/json")
                .if_match(etag);

            if self.settings.encrypt() {
                request = request.server_side_encryption(ServerSideEncryption::Aes256);
            }

            match request
                .customize()
                .config_override(cleanup_operation_config())
                .send()
                .await
            {
                Ok(_) => Ok(true),
                Err(err) if is_conditional_write_conflict(&err) => Ok(false),
                Err(err) => Err(BackendError::from(
                    AwsError::from_sdk_error("s3.PutObject", err)
                        .bucket(self.settings.bucket())
                        .key(self.lock_key()),
                )),
            }
        })
        .await
    }

    async fn write_state_for_cleanup_operation(
        &self,
        state: &StateFile,
        write_lock: StateWriteLock<'_>,
    ) -> BackendResult<crate::StateWritten> {
        self.write_state_conditionally(state, StateWriteOperation::Cleanup, write_lock)
            .await
    }

    /// Write a lock file to S3 using conditional headers for atomic acquisition.
    async fn write_lock(
        &self,
        lock: &LockInfo,
        if_none_match: Option<&str>,
        if_match: Option<&str>,
    ) -> BackendResult<bool> {
        let body = Self::lock_body(lock)?;

        let mut request = self
            .client
            .put_object()
            .bucket(self.settings.bucket())
            .key(self.lock_key())
            .body(ByteStream::from(body))
            .content_type("application/json");

        if self.settings.encrypt() {
            request = request.server_side_encryption(ServerSideEncryption::Aes256);
        }

        if let Some(value) = if_none_match {
            request = request.if_none_match(value);
        }

        if let Some(value) = if_match {
            request = request.if_match(value);
        }

        match request.send().await {
            Ok(_) => Ok(true),
            Err(err) if is_conditional_write_conflict(&err) => Ok(false),
            Err(err) => Err(BackendError::from(
                AwsError::from_sdk_error("s3.PutObject", err)
                    .bucket(self.settings.bucket())
                    .key(self.lock_key()),
            )),
        }
    }

    /// Delete the lock file from S3
    async fn delete_lock(&self) -> BackendResult<()> {
        let lock_key = self.lock_key();
        self.client
            .delete_object()
            .bucket(self.settings.bucket())
            .key(&lock_key)
            .send()
            .await
            .map_err(|e| {
                BackendError::from(
                    AwsError::from_sdk_error("s3.DeleteObject", e)
                        .bucket(self.settings.bucket())
                        .key(&lock_key),
                )
            })?;

        Ok(())
    }

    async fn delete_lock_for_cleanup(&self) -> BackendResult<()> {
        let lock_key = self.lock_key();
        self.with_cleanup_operation_timeout(CleanupRequest::DeleteLock, async {
            self.client
                .delete_object()
                .bucket(self.settings.bucket())
                .key(&lock_key)
                .customize()
                .config_override(cleanup_operation_config())
                .send()
                .await
                .map_err(|err| {
                    BackendError::from(
                        AwsError::from_sdk_error("s3.DeleteObject", err)
                            .bucket(self.settings.bucket())
                            .key(&lock_key),
                    )
                })?;
            Ok(())
        })
        .await
    }

    /// Get the bucket name
    pub fn bucket_name(&self) -> &str {
        self.settings.bucket()
    }

    // Keep existing in-process test setup on the S3-only typed creation path.
    #[cfg(test)]
    pub(super) async fn create_bucket(&self) -> BackendResult<()> {
        S3Bootstrap::new(self)
            .auto_create()
            .create(&carina_core::shutdown::testing::cleanup_section())
            .await
    }

    #[cfg(test)]
    pub(super) async fn bucket_exists(&self) -> BackendResult<bool> {
        match self.storage_readiness().await? {
            StorageReadiness::Ready => Ok(true),
            StorageReadiness::Provisionable(_) => Ok(false),
            StorageReadiness::Unavailable(unavailable) => Err(unavailable.into_error()),
        }
    }
}

#[async_trait]
impl StateBackend for S3Backend {
    fn cleanup_budget(&self) -> CleanupBudget {
        self.settings.cleanup_budget()
    }

    async fn read_state(&self) -> BackendResult<Option<StateFile>> {
        let state_location = self.state_location();
        match self.get_state_object().await? {
            Some((bytes, etag)) => {
                let state = state::load_state_bytes(&bytes)
                    .map_err(|error| error.with_state_read_remote_location(&state_location))?;
                self.set_cached_state_etag(
                    etag.map_or(CachedStateEtag::Unknown, CachedStateEtag::Etag),
                );
                Ok(Some(state))
            }
            None => {
                self.set_cached_state_etag(CachedStateEtag::Absent);
                Ok(None)
            }
        }
    }

    async fn read_state_bytes(&self) -> BackendResult<Option<RawState>> {
        let state_location = self.state_location();
        Ok(self
            .get_state_object()
            .await?
            .map(|(bytes, _)| RawState::remote(bytes, state_location)))
    }

    async fn write_state(
        &self,
        state: &StateFile,
        _section: &carina_core::shutdown::CleanupSection,
    ) -> BackendResult<crate::StateWritten> {
        self.write_state_conditionally(state, StateWriteOperation::Normal, StateWriteLock::Unlocked)
            .await
    }

    async fn acquire_lock(
        &self,
        operation: &str,
        section: carina_core::shutdown::CleanupSection,
    ) -> BackendResult<crate::HeldLock> {
        let lock = crate::HeldLock::new(LockInfo::new(operation), section);
        loop {
            if self.write_lock_if_absent(&lock).await? {
                return Ok(lock);
            }

            let Some((existing_lock, etag)) = self.read_lock_with_etag().await? else {
                continue;
            };

            if !existing_lock.is_expired() {
                return Err(BackendError::locked(&existing_lock));
            }

            if self.replace_lock_if_match(&lock, &etag).await? {
                return Ok(lock);
            }
        }
    }

    async fn renew_lock(&self, lock: &crate::HeldLock) -> BackendResult<crate::HeldLock> {
        // Read the current lock and its ETag
        let Some((existing_lock, etag)) = self.read_lock_with_etag().await? else {
            return Err(BackendError::LockNotHeld(
                "lock file no longer exists".to_string(),
            ));
        };

        if existing_lock.id() != lock.id() {
            return Err(BackendError::LockNotHeld(format!(
                "lock {} was replaced by {}",
                lock.id(),
                existing_lock.id()
            )));
        }

        // Write a renewed lock, conditioned on the current ETag
        let renewed = lock.renewed();
        if !self.replace_lock_if_match(&renewed, &etag).await? {
            return Err(BackendError::LockNotHeld(
                "lock was modified concurrently during renewal".to_string(),
            ));
        }

        Ok(renewed)
    }

    async fn write_state_locked(
        &self,
        state: &StateFile,
        lock: &crate::HeldLock,
    ) -> BackendResult<crate::StateWritten> {
        self.verify_state_write_lock(lock, StateWriteOperation::Normal)
            .await?;
        self.write_state_conditionally(
            state,
            StateWriteOperation::Normal,
            StateWriteLock::Locked(lock),
        )
        .await
    }

    async fn write_state_for_cleanup(
        &self,
        state: &StateFile,
        _permit: &crate::CleanupPermit<'_>,
        _section: &carina_core::shutdown::CleanupSection,
    ) -> BackendResult<crate::StateWritten> {
        self.write_state_for_cleanup_operation(state, StateWriteLock::Unlocked)
            .await
    }

    async fn write_state_locked_for_cleanup(
        &self,
        state: &StateFile,
        lock: &crate::HeldLock,
        _permit: &crate::CleanupPermit<'_>,
    ) -> BackendResult<crate::StateWritten> {
        // Releasing first, or racing release against this write, is unsafe:
        // another process could acquire the now-free lock after our ownership
        // check but before the state PUT. Keep state-before-release.
        // We also cannot skip renewal because a long apply may be near its TTL;
        // the conditional renewal both proves ownership and establishes a fresh
        // exclusive lease. Reusing that proof for the state PUT removes the
        // second lock GET from the normal renew + write_state_locked sequence.
        let Some((existing_lock, etag)) = self.read_lock_with_etag_for_cleanup().await? else {
            return Err(BackendError::LockNotHeld(
                "lock file no longer exists".to_string(),
            ));
        };

        if existing_lock.id() != lock.id() {
            return Err(BackendError::LockNotHeld(format!(
                "lock {} was replaced by {}",
                lock.id(),
                existing_lock.id()
            )));
        }

        let renewed = lock.renewed();
        if !self
            .replace_lock_if_match_for_cleanup(&renewed, &etag)
            .await?
        {
            return Err(BackendError::LockNotHeld(
                "lock was modified concurrently during cancellation cleanup".to_string(),
            ));
        }

        self.write_state_for_cleanup_operation(state, StateWriteLock::Locked(&renewed))
            .await
    }

    async fn release_lock(&self, lock: &crate::HeldLock) -> BackendResult<()> {
        // Verify the lock exists and matches
        if let Some(existing_lock) = self.read_lock().await? {
            if existing_lock.id() != lock.id() {
                return Err(BackendError::LockMismatch {
                    expected: lock.id().to_owned(),
                    actual: existing_lock.id().to_owned(),
                });
            }
        } else {
            return Err(BackendError::LockNotFound(lock.id().to_owned()));
        }

        self.delete_lock().await
    }

    async fn release_lock_for_cleanup(
        &self,
        lock: &crate::HeldLock,
        _permit: &crate::CleanupPermit<'_>,
    ) -> BackendResult<()> {
        let Some((existing_lock, _etag)) = self.read_lock_with_etag_for_cleanup().await? else {
            return Err(BackendError::LockNotFound(lock.id().to_owned()));
        };

        if existing_lock.id() != lock.id() {
            return Err(BackendError::LockMismatch {
                expected: lock.id().to_owned(),
                actual: existing_lock.id().to_owned(),
            });
        }

        self.delete_lock_for_cleanup().await
    }

    async fn force_unlock(&self, lock_id: &str) -> BackendResult<()> {
        // Verify a lock exists
        if let Some(existing_lock) = self.read_lock().await? {
            if existing_lock.id() != lock_id {
                return Err(BackendError::LockMismatch {
                    expected: lock_id.to_string(),
                    actual: existing_lock.id().to_owned(),
                });
            }
        } else {
            return Err(BackendError::LockNotFound(lock_id.to_string()));
        }

        self.delete_lock().await
    }

    async fn storage_readiness(&self) -> BackendResult<StorageReadiness> {
        let result = self
            .client
            .head_bucket()
            .bucket(self.settings.bucket())
            .send()
            .await;

        match result {
            Ok(_) => Ok(StorageReadiness::Ready),
            Err(err) => {
                if is_missing_head_bucket_response(&err) {
                    if self.settings.auto_create() {
                        Ok(StorageReadiness::Provisionable(S3Bootstrap::new(self)))
                    } else {
                        Ok(StorageReadiness::Unavailable(
                            crate::StorageUnavailable::new(
                                S3AutoCreateDisabled::new(&self.settings).into(),
                            ),
                        ))
                    }
                } else {
                    Err(BackendError::from(
                        AwsError::from_sdk_error("s3.HeadBucket", err)
                            .bucket(self.settings.bucket()),
                    ))
                }
            }
        }
    }
}

/// Check if an S3 error is a "not found" error
fn is_not_found_error<E: std::fmt::Debug>(err: &aws_sdk_s3::error::SdkError<E>) -> bool {
    // Check the raw HTTP response status
    if let Some(raw) = err.raw_response() {
        return raw.status().as_u16() == 404;
    }
    false
}

/// Build an S3 client configured for the given region.
async fn build_s3_client(region: &str) -> Client {
    let aws_config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_sdk_s3::config::Region::new(region.to_string()))
        .load()
        .await;
    Client::new(&aws_config)
}

/// Resolve the region the SDK's standard chain (env vars, shared config
/// profile, IMDS, etc.) provides, if any. Returns `None` when the chain
/// has nothing configured.
async fn sdk_chain_region() -> Option<String> {
    aws_config::defaults(aws_config::BehaviorVersion::latest())
        .load()
        .await
        .region()
        .map(|r| r.as_ref().to_string())
        .filter(|s| !s.is_empty())
}

/// Resolve the region the S3 backend should use.
///
/// Priority: explicit schema-resolved `region` from the backend block > region
/// from the AWS SDK chain. If neither yields a region, return a configuration
/// error rather than silently picking a default endpoint.
fn resolve_region(explicit: Option<&str>, sdk_chain: Option<&str>) -> BackendResult<String> {
    if let Some(value) = explicit {
        return Ok(value.to_string());
    }
    if let Some(value) = sdk_chain {
        return Ok(value.to_string());
    }
    Err(BackendError::configuration(REGION_UNRESOLVED_MESSAGE))
}

fn is_conditional_write_conflict_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some("ConditionalRequestConflict" | "PreconditionFailed")
    )
}

fn is_conditional_write_conflict<E>(err: &aws_sdk_s3::error::SdkError<E>) -> bool
where
    E: std::fmt::Debug + ProvideErrorMetadata,
{
    if let Some(raw) = err.raw_response() {
        return matches!(raw.status().as_u16(), 409 | 412);
    }

    err.as_service_error()
        .is_some_and(|service_err| is_conditional_write_conflict_code(service_err.code()))
}

/// Returns `true` if a `HeadBucket` error means the bucket is absent.
///
/// `HeadBucket` is an HTTP `HEAD` request, so an absent bucket is a 404
/// with no response body — the SDK cannot always resolve that into the
/// typed `HeadBucketError::NotFound` variant and may leave it
/// `Unhandled`. The HTTP status is therefore the reliable signal: a 404
/// is a missing bucket regardless of how the SDK classified it. This is
/// the same approach as `is_not_found_error` (used for `GetObject`),
/// which also keys off `raw_response().status()`.
///
/// When no raw response is attached at all — a connection/dispatch
/// failure rather than a service response — there is no evidence the
/// bucket was reported absent, so this returns `false` and `storage_readiness`
/// surfaces the underlying error.
fn is_missing_head_bucket_response(err: &aws_sdk_s3::error::SdkError<HeadBucketError>) -> bool {
    err.raw_response()
        .is_some_and(|raw| raw.status().as_u16() == 404)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ResourceState;
    use aws_sdk_s3::error::{ErrorMetadata, SdkError};
    use std::time::Duration;

    #[test]
    fn env_backend_diagnostics_show_public_bucket_without_network() {
        let config =
            carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::new([(
                "CARINA_4409_BUCKET".to_string(),
                "bucket-from-env".into(),
            )]));
        let mut parsed = carina_core::parser::parse_file(
            "backend s3 { bucket = env('CARINA_4409_BUCKET') key = 'state.json' auto_create = false }",
            std::path::Path::new("backend.crn"),
            &config,
        )
        .unwrap();
        carina_core::parser::resolve_resource_refs_with_config(&mut parsed, &config).unwrap();
        let resolved = crate::BackendConfig::try_from(parsed.backend.as_ref().unwrap()).unwrap();
        let settings = resolved.as_s3().unwrap();
        let actual = [
            S3AutoCreateDisabled::new(settings).to_string(),
            crate::BackendSelection::for_bucket_delete(settings, "requested-bucket")
                .unwrap_err()
                .to_string(),
            format!("{settings:?}"),
        ];
        assert_eq!(
            actual,
            [
                "Backend bucket 'bucket-from-env' not found and auto_create is disabled. Create the bucket, or set auto_create = true in the backend block.",
                "Bucket name 'requested-bucket' does not match backend configuration bucket 'bucket-from-env'.",
                "S3BackendSettings { bucket: \"bucket-from-env\", key: \"state.json\", region: None, encrypt: None, auto_create: Some(false) }",
            ]
        );
    }

    #[test]
    fn test_resolve_region_prefers_explicit_over_sdk_chain() {
        let resolved = resolve_region(Some("ap-northeast-1"), Some("us-east-1")).unwrap();
        assert_eq!(resolved, "ap-northeast-1");
    }

    #[test]
    fn test_resolve_region_falls_back_to_sdk_chain() {
        let resolved = resolve_region(None, Some("ap-northeast-1")).unwrap();
        assert_eq!(resolved, "ap-northeast-1");
    }

    #[test]
    fn test_resolve_region_errors_when_unresolved() {
        let err = resolve_region(None, None).unwrap_err();
        match err {
            BackendError::Configuration(msg) => {
                assert!(
                    msg.contains("region"),
                    "expected message to mention region, got: {msg}"
                );
                assert!(
                    msg.contains("AWS_REGION") || msg.contains("profile"),
                    "expected message to mention SDK chain hints, got: {msg}"
                );
            }
            other => panic!("expected Configuration error, got: {other:?}"),
        }
    }

    // Pin the byte-level shape so the S3-stored lock body matches
    // the trailing-newline convention used by the state body (#2754)
    // and the local backend (#2721, #2583).
    #[test]
    fn lock_body_ends_with_trailing_newline() {
        let lock = LockInfo::new("apply");
        let bytes = S3Backend::lock_body(&lock).unwrap();
        assert_eq!(
            bytes.last().copied(),
            Some(b'\n'),
            "S3 lock body must end with a trailing newline; got {:?}",
            bytes.last().map(|b| *b as char),
        );
    }

    // Pin the byte-level shape so the S3-stored carina.state.json
    // body matches the trailing-newline convention used by the local
    // backend (#2721).
    #[test]
    fn state_body_ends_with_trailing_newline() {
        let mut state = StateFile::new();
        state.increment_serial();
        let bytes = S3Backend::state_body(&state).unwrap();
        assert_eq!(
            bytes.last().copied(),
            Some(b'\n'),
            "S3 state body must end with a trailing newline; got {:?}",
            bytes.last().map(|b| *b as char),
        );
    }

    #[test]
    fn state_body_reports_duplicate_identity_as_invalid_state() {
        let resource = ResourceState::new("ec2.Vpc", "network", "aws");
        let state = StateFile::from_unchecked_resources_for_test(vec![resource.clone(), resource]);

        let error = S3Backend::state_body(&state)
            .expect_err("duplicate identity must be rejected before serialization");

        assert!(
            matches!(&error, BackendError::InvalidState(message) if message.contains("duplicate resource identity")
                && message.contains("aws")
                && message.contains("ec2.Vpc")
                && message.contains("network")),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn cancellation_cleanup_s3_operations_have_a_bounded_single_attempt_budget() {
        let settings =
            S3BackendSettings::from_url_parts("test-bucket".into(), "state.json".into()).unwrap();
        let budget = settings.cleanup_budget();
        let config = cleanup_operation_config().build();
        let retry = config
            .retry_config()
            .expect("cleanup operation must override the SDK retry policy");
        let timeout = config
            .timeout_config()
            .expect("cleanup operation must override the SDK timeout policy");

        assert_eq!(
            retry.max_attempts(),
            1,
            "cleanup cannot spend time retrying"
        );
        assert_eq!(
            timeout.operation_timeout(),
            Some(Duration::from_millis(300))
        );
        assert_eq!(budget.state_flush(), Duration::from_secs(1));
        assert_eq!(
            timeout.operation_attempt_timeout(),
            Some(CLEANUP_REQUEST_TIMEOUT)
        );
        assert!(
            CLEANUP_REQUEST_TIMEOUT * 5 < budget.total(),
            "three state calls plus two lock-release calls must fit inside the 2s cleanup deadline"
        );
    }

    #[test]
    fn test_lock_key() {
        // We can't easily test this without mocking AWS, so just verify the format
        let key = "path/to/state.json";
        let expected_lock_key = "path/to/state.json.lock";
        assert_eq!(format!("{}.lock", key), expected_lock_key);
    }

    /// Build a `HeadBucket` raw HTTP response with the given status, so
    /// the HTTP-status-based classifier can be exercised without a live
    /// SDK call.
    fn head_bucket_http_response(status: u16) -> aws_smithy_runtime_api::http::Response {
        aws_smithy_runtime_api::http::Response::new(
            status.try_into().unwrap(),
            aws_smithy_types::body::SdkBody::empty(),
        )
    }

    #[test]
    fn round13_s3_dispatched_put_5xx_service_errors_are_unconfirmed() {
        use aws_sdk_s3::operation::put_object::PutObjectError;
        let settings =
            S3BackendSettings::from_url_parts("test-bucket".into(), "state.json".into()).unwrap();
        for (status, code) in [
            (500, "InternalError"),
            (503, "SlowDown"),
            (503, "ServiceUnavailable"),
        ] {
            let error = state_put_error(
                SdkError::service_error(
                    PutObjectError::generic(ErrorMetadata::builder().code(code).build()),
                    head_bucket_http_response(status),
                ),
                &settings,
            );
            assert!(
                matches!(&error, BackendError::UnconfirmedStateSave { .. }),
                "HTTP {status} {code}: {error:?}"
            );
            assert_eq!(
                error.save_failure_kind(),
                crate::SaveFailureKind::Unconfirmed
            );
        }
    }

    #[test]
    fn round14_s3_throttled_put_service_errors_are_unconfirmed() {
        use aws_sdk_s3::operation::put_object::PutObjectError;
        let settings =
            S3BackendSettings::from_url_parts("test-bucket".into(), "state.json".into()).unwrap();
        for (status, code) in [(429, "TooManyRequests"), (400, "SlowDown")] {
            let error = state_put_error(
                SdkError::service_error(
                    PutObjectError::generic(ErrorMetadata::builder().code(code).build()),
                    head_bucket_http_response(status),
                ),
                &settings,
            );
            assert!(
                matches!(&error, BackendError::UnconfirmedStateSave { .. }),
                "HTTP {status} {code}: {error:?}"
            );
            assert_eq!(
                error.save_failure_kind(),
                crate::SaveFailureKind::Unconfirmed
            );
        }
    }

    #[test]
    fn round13_s3_rejected_or_undispatched_put_is_a_definite_failure() {
        use aws_sdk_s3::operation::put_object::PutObjectError;
        let settings =
            S3BackendSettings::from_url_parts("test-bucket".into(), "state.json".into()).unwrap();
        for (status, code) in [
            (400, "InvalidRequest"),
            (403, "AccessDenied"),
            (412, "PreconditionFailed"),
        ] {
            let error = state_put_error(
                SdkError::service_error(
                    PutObjectError::generic(ErrorMetadata::builder().code(code).build()),
                    head_bucket_http_response(status),
                ),
                &settings,
            );
            assert!(matches!(&error, BackendError::Storage(_)), "{error:?}");
            assert_eq!(error.save_failure_kind(), crate::SaveFailureKind::Failed);
        }
        assert_eq!(
            state_put_error(SdkError::construction_failure("not dispatched"), &settings)
                .save_failure_kind(),
            crate::SaveFailureKind::Failed
        );
    }

    #[test]
    fn test_is_missing_head_bucket_response_for_typed_not_found_with_404() {
        // The SDK resolved the 404 into the typed NotFound variant.
        let err = SdkError::service_error(
            HeadBucketError::NotFound(aws_sdk_s3::types::error::NotFound::builder().build()),
            head_bucket_http_response(404),
        );
        assert!(is_missing_head_bucket_response(&err));
    }

    #[test]
    fn test_is_missing_head_bucket_response_for_unhandled_404() {
        // The SDK left the 404 as an Unhandled error — e.g. when the
        // response carries an error body the typed parser does not
        // expect (this is exactly what an in-process S3 mock can emit).
        // The HTTP status must still classify it as a missing bucket.
        let err = SdkError::service_error(
            HeadBucketError::generic(ErrorMetadata::builder().code("NoSuchBucket").build()),
            head_bucket_http_response(404),
        );
        assert!(is_missing_head_bucket_response(&err));
    }

    #[test]
    fn test_is_missing_head_bucket_response_rejects_non_404_status() {
        // A 403 (e.g. AccessDenied) is not a missing bucket.
        let err = SdkError::service_error(
            HeadBucketError::generic(ErrorMetadata::builder().code("AccessDenied").build()),
            head_bucket_http_response(403),
        );
        assert!(!is_missing_head_bucket_response(&err));
    }

    #[test]
    fn test_is_missing_head_bucket_response_rejects_error_without_raw_response() {
        // A construction/dispatch failure carries no HTTP response, so
        // there is no evidence the bucket is absent — this must not be
        // classified as a missing bucket.
        let err: SdkError<HeadBucketError> =
            SdkError::construction_failure("no raw response attached");
        assert!(!is_missing_head_bucket_response(&err));
    }

    #[test]
    fn test_is_conditional_write_conflict_code() {
        assert!(is_conditional_write_conflict_code(Some(
            "ConditionalRequestConflict"
        )));
        assert!(is_conditional_write_conflict_code(Some(
            "PreconditionFailed"
        )));
        assert!(!is_conditional_write_conflict_code(Some("AccessDenied")));
        assert!(!is_conditional_write_conflict_code(None));
    }

    // carina-rs/carina#2603: BackendError::Storage must surface the
    // operation, bucket/key context, and the entire source-error
    // chain (AWS code, message, request id, ...) — not collapse to
    // the literal `"AWS error: service error"` that hid every clue
    // the user needed when CI failures happened in OIDC-assumed
    // roles where reproducing locally is awkward.

    /// Stand-in for an SDK error chain. Wrapped causes flow through
    /// `source()`, mirroring how `aws-smithy-runtime` exposes the
    /// underlying response/code/message.
    #[derive(Debug)]
    struct ChainErr {
        msg: &'static str,
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    }

    impl std::fmt::Display for ChainErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.msg)
        }
    }

    impl std::error::Error for ChainErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source.as_deref().map(|e| e as &dyn std::error::Error)
        }
    }

    #[test]
    fn aws_error_display_preserves_full_message_without_exposing_source() {
        let aws = AwsError::new(
            "s3.GetObject",
            ChainErr {
                msg: "service error",
                source: Some(Box::new(ChainErr {
                    msg: "access denied",
                    source: None,
                })),
            },
        )
        .bucket("my-bucket")
        .key("path/to/state.json")
        .with_status(403)
        .with_code("AccessDenied")
        .with_aws_message("The request is not authorized")
        .with_request_id("request-123")
        .with_extended_request_id("extended-456");
        let err = BackendError::from(aws);

        assert_eq!(
            err.to_string(),
            r#"AWS error
  operation: s3.GetObject
  bucket: my-bucket
  key: path/to/state.json
  status: 403 AccessDenied
  message: The request is not authorized
  request_id: request-123
  extended_request_id: extended-456
  cause: service error: access denied"#
        );
        assert!(std::error::Error::source(&err).is_none());
    }

    /// Legacy chain-walk fallback shape (no structured response
    /// fields populated): operation + bucket appear as labeled
    /// lines, the source chain is joined into a single `cause:`
    /// line that walks the full `source()` chain. Updated for
    /// carina#3235 — the `cause[N]:` depth-numbered form is gone,
    /// replaced by a single labeled line that still surfaces every
    /// level joined with `: `.
    #[test]
    fn aws_error_display_renders_operation_and_source_chain() {
        let inner = ChainErr {
            msg: "AccessDenied: User: arn:aws:sts::… is not authorized to perform: s3:HeadBucket",
            source: None,
        };
        let outer = ChainErr {
            msg: "service error",
            source: Some(Box::new(inner)),
        };
        let aws = AwsError::new("s3.HeadBucket", outer).bucket("carina-registry-state-dev");
        let err = BackendError::from(aws);

        let rendered = err.to_string();
        assert!(rendered.starts_with("AWS error\n"), "got:\n{}", rendered);
        assert!(
            rendered.contains("operation: s3.HeadBucket"),
            "operation must be visible. got:\n{}",
            rendered
        );
        assert!(
            rendered.contains("bucket: carina-registry-state-dev"),
            "bucket must be visible. got:\n{}",
            rendered
        );
        assert!(
            rendered.contains("  cause: service error: AccessDenied"),
            "outer cause + deeper source chain must both surface on the \
             single `cause:` line, got:\n{}",
            rendered
        );
        // Negative assertion: the legacy depth-numbered `cause[N]:`
        // shape that #3235 wanted gone must not reappear.
        assert!(
            !rendered.contains("cause[0]:"),
            "legacy cause[N] shape must not reappear, got:\n{}",
            rendered
        );
    }

    #[test]
    fn aws_error_display_includes_key_when_set() {
        let aws = AwsError::new(
            "s3.GetObject",
            ChainErr {
                msg: "NoSuchKey",
                source: None,
            },
        )
        .bucket("my-bucket")
        .key("path/to/state.json");
        let err = BackendError::from(aws);

        let rendered = err.to_string();
        assert!(
            rendered.contains("operation: s3.GetObject")
                && rendered.contains("bucket: my-bucket")
                && rendered.contains("key: path/to/state.json"),
            "operation/bucket/key must all be present. got:\n{}",
            rendered
        );
    }

    /// carina#3235: when the SDK error metadata is populated, the
    /// rendered message must surface `status`, `code` (combined on
    /// one line), AWS error `message`, and `request_id` as labeled
    /// lines instead of the legacy `cause[N]: …` chain that buries
    /// them behind SDK-internal scaffolding.
    #[test]
    fn aws_error_display_renders_structured_fields() {
        let aws = AwsError::new(
            "s3.HeadBucket",
            ChainErr {
                msg: "AccessDenied (deep chain, suppressed by structured render)",
                source: None,
            },
        )
        .bucket("carina-rs-state")
        .with_status(403)
        .with_code("AccessDenied")
        .with_aws_message(
            "User: arn:aws:sts::151116838382:assumed-role/carina-bootstrap/GitHubActions \
             is not authorized to perform: s3:ListBucket on resource: \
             \"arn:aws:s3:::carina-rs-state\"",
        )
        .with_request_id("K0Q1D04FARNCQD7P");
        let err = BackendError::from(aws);
        let rendered = err.to_string();
        let lines: Vec<&str> = rendered.lines().collect();

        assert!(
            lines.contains(&"  status: 403 AccessDenied"),
            "status+code must render on one line as `<status> <code>`, got:\n{}",
            rendered
        );
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("  message: User: arn:aws:sts::")),
            "message must render as its own labeled line, got:\n{}",
            rendered
        );
        assert!(
            lines.contains(&"  request_id: K0Q1D04FARNCQD7P"),
            "request_id must render on its own labeled line, got:\n{}",
            rendered
        );
        // The legacy `cause[N]:` chain output must NOT appear once
        // structured fields are present — that was the noise #3235
        // wanted gone.
        assert!(
            !rendered.contains("cause[0]:"),
            "legacy cause[N] chain must be suppressed when structured \
             fields are set, got:\n{}",
            rendered
        );
    }

    /// carina#3235: transport-level failures (DNS, TLS handshake,
    /// network timeout) have no HTTP response, so `status`/`code`/
    /// `message`/`request_id` won't be set. The renderer must fall
    /// back to walking the source chain so the underlying
    /// `connection refused` etc. is still visible.
    #[test]
    fn aws_error_display_falls_back_to_chain_walk_when_no_structured_fields() {
        let aws = AwsError::new(
            "s3.HeadBucket",
            ChainErr {
                msg: "connection refused",
                source: None,
            },
        )
        .bucket("carina-rs-state");
        let err = BackendError::from(aws);
        let rendered = err.to_string();
        assert!(
            rendered.contains("connection refused"),
            "transport diagnostic must surface via the legacy chain walk \
             when no structured fields are set, got:\n{}",
            rendered
        );
    }

    /// carina#3235: when both structured fields AND a cause chain are
    /// populated (the realistic shape after `from_sdk_error` is
    /// added — the SDK error itself stays in `source` even after
    /// extraction), the renderer surfaces both — structured fields as
    /// labeled lines, then `cause: <chain>` at the bottom so transport
    /// detail isn't lost. This mirrors carina-core's renderer
    /// (carina#3242 design D5).
    #[test]
    fn aws_error_display_appends_cause_chain_when_both_populated() {
        let aws = AwsError::new(
            "s3.HeadBucket",
            ChainErr {
                msg: "transport: tls handshake failed",
                source: None,
            },
        )
        .bucket("carina-rs-state")
        .with_status(500)
        .with_code("InternalError")
        .with_aws_message("Server error");
        let err = BackendError::from(aws);
        let rendered = err.to_string();
        assert!(
            rendered.contains("\n  cause: transport: tls handshake failed"),
            "cause must render as its own labeled line at the bottom when \
             both structured fields and cause are populated, got:\n{}",
            rendered
        );
    }

    /// carina#3235: S3 returns a second id (`x-amz-id-2`) alongside
    /// the primary `x-amzn-RequestId`; AWS Support routinely asks
    /// for both. The rendered output must include
    /// `extended_request_id:` when populated.
    #[test]
    fn aws_error_display_includes_extended_request_id_when_set() {
        let aws = AwsError::new(
            "s3.HeadBucket",
            ChainErr {
                msg: "AccessDenied (deep chain, suppressed by structured render)",
                source: None,
            },
        )
        .bucket("carina-rs-state")
        .with_status(403)
        .with_code("AccessDenied")
        .with_request_id("K0Q1D04FARNCQD7P")
        .with_extended_request_id("abc123def456==");
        let err = BackendError::from(aws);
        let rendered = err.to_string();
        assert!(
            rendered
                .lines()
                .any(|l| l == "  extended_request_id: abc123def456=="),
            "extended_request_id must render on its own labeled line, got:\n{}",
            rendered
        );
    }

    /// carina#3235: `from_sdk_error` extracts `status` / `code` /
    /// `aws_message` / `request_id` / `extended_request_id` from a
    /// real `SdkError::ServiceError`. This is the path provider call
    /// sites take (vs. the builder-style construction the renderer
    /// tests use), so a direct unit test on the extraction is
    /// load-bearing.
    #[test]
    fn from_sdk_error_extracts_metadata_from_service_error() {
        use aws_sdk_s3::error::SdkError;
        use aws_sdk_s3::operation::head_bucket::HeadBucketError;
        use aws_sdk_s3::types::error::NotFound;
        use aws_smithy_runtime_api::http::Response;
        use aws_smithy_runtime_api::http::StatusCode;
        use aws_smithy_types::body::SdkBody;
        use aws_smithy_types::error::ErrorMetadata;

        // Build a synthetic SDK error: NotFound with status 404 +
        // metadata code/message + a populated x-amzn-RequestId
        // header so the request-id extraction can be exercised.
        let meta = ErrorMetadata::builder()
            .code("NoSuchBucket")
            .message("The specified bucket does not exist")
            .build();
        let inner_err = HeadBucketError::NotFound(NotFound::builder().meta(meta).build());
        let raw = Response::new(StatusCode::try_from(404u16).unwrap(), SdkBody::empty());
        let sdk_err = SdkError::service_error(inner_err, raw);

        let aws = AwsError::from_sdk_error("s3.HeadBucket", sdk_err);
        assert_eq!(aws.status, Some(404));
        assert_eq!(aws.code.as_deref(), Some("NoSuchBucket"));
        assert_eq!(
            aws.aws_message.as_deref(),
            Some("The specified bucket does not exist"),
        );
    }

    #[test]
    fn aws_error_display_omits_optional_fields_when_unset() {
        // Some operations (e.g. HeadBucket) have no key; a future
        // operation may also have no bucket. The renderer should
        // simply skip those lines instead of writing empty stubs.
        let aws = AwsError::new(
            "s3.HeadBucket",
            ChainErr {
                msg: "AccessDenied",
                source: None,
            },
        )
        .bucket("my-bucket");
        let err = BackendError::from(aws);
        let rendered = err.to_string();
        assert!(rendered.contains("bucket: my-bucket"));
        assert!(
            !rendered.contains("key:"),
            "no key was set; the key line must be omitted. got:\n{}",
            rendered
        );
    }
}
