//! State backend trait and error types

use async_trait::async_trait;
use carina_core::hint::ProjectCommand;
use carina_core::paths::DisplayPath;
use carina_core::resource::{AbsoluteBindingAddress, ResourceIdentityError};
use chrono::{DateTime, Utc};
use std::path::Path;
use thiserror::Error;

use crate::lock::{LockInfo, format_lock_expiry, format_lock_last_updated};
use crate::state::{PublishedExports, StateFile};

/// A persisted resource row whose identity cannot be represented by the
/// resolved-only state model.
#[derive(Debug)]
pub struct InvalidResourceIdentityError {
    resource_index: usize,
    provider: String,
    resource_type: String,
    identifier: Option<String>,
    state_location: Option<String>,
    source: ResourceIdentityError,
}

impl InvalidResourceIdentityError {
    pub(crate) fn new(
        resource_index: usize,
        provider: String,
        resource_type: String,
        identifier: Option<String>,
        source: ResourceIdentityError,
    ) -> Self {
        Self {
            resource_index,
            provider,
            resource_type,
            identifier,
            state_location: None,
            source,
        }
    }

    fn set_state_location(&mut self, location: String) {
        self.state_location = Some(location);
    }

    /// Typed identity validation failure retained by this terminal diagnostic.
    pub fn identity_error(&self) -> &ResourceIdentityError {
        &self.source
    }

    /// Render the recovery steps with a command appropriate to the caller's
    /// project context.
    pub fn render_with_plan_command(&self, plan_command: &str) -> String {
        let location = self
            .state_location
            .as_deref()
            .map(|location| format!(" at {location}"))
            .unwrap_or_default();
        let identifier = self
            .identifier
            .as_ref()
            .map(|identifier| format!(", identifier={identifier:?}"))
            .unwrap_or_default();
        format!(
            "Invalid state file{location}: resources[{}] has an empty identity \
             (provider={:?}, resource_type={:?}{identifier}). It was written by an older Carina \
             version and is rejected because an empty identity can no longer be matched to a \
             resource. Back up the state file, then remove this row. Run `{plan_command}`; the \
             resource that owned it appears as a create with its newly assigned identity. Put the \
             row back with `identity` set to that value (keep its `identifier` and attributes), \
             or leave it removed if the resource is no longer managed.\nCause: {}",
            self.resource_index, self.provider, self.resource_type, self.source,
        )
    }
}

impl std::fmt::Display for InvalidResourceIdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let plan_command = ProjectCommand::new("plan", Path::new(".")).to_string();
        f.write_str(&self.render_with_plan_command(&plan_command))
    }
}

impl std::error::Error for InvalidResourceIdentityError {}

/// A state JSON decoding failure with its backend location and structural JSON
/// path retained separately from serde's typed terminal error.
#[derive(Debug)]
pub struct InvalidStateJsonError {
    context: String,
    json_path: String,
    state_location: Option<String>,
    source: serde_json::Error,
}

impl InvalidStateJsonError {
    pub(crate) fn new(context: String, json_path: String, source: serde_json::Error) -> Self {
        Self {
            context,
            json_path,
            state_location: None,
            source,
        }
    }

    fn set_state_location(&mut self, location: String) {
        self.state_location = Some(location);
    }
}

impl std::fmt::Display for InvalidStateJsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(location) = &self.state_location {
            writeln!(f, "Failed to read state file at {location}")?;
        }
        write!(
            f,
            "{}: {} at JSON location {}. The state file is corrupted or hand-edited; restore it from a backup.",
            self.context, self.source, self.json_path
        )
    }
}

impl std::error::Error for InvalidStateJsonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// A checked persisted-address transformation failed to deserialize its
/// result. Keep the original typed address and serde error for diagnostics.
#[derive(Debug)]
pub struct InvalidCanonicalBindingError {
    binding: AbsoluteBindingAddress,
    state_location: Option<String>,
    source: serde_json::Error,
}

impl std::fmt::Display for InvalidCanonicalBindingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(location) = &self.state_location {
            writeln!(f, "Failed to read state file at {location}")?;
        }
        write!(
            f,
            "Invalid state file: cannot canonicalize persisted binding address {:?}: {}",
            self.binding.as_str(),
            self.source,
        )
    }
}

impl std::error::Error for InvalidCanonicalBindingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Keep the concrete backend failure available for classification while
/// rendering the upstream context and inner diagnostic as one terminal error.
#[derive(Debug, Error)]
#[error("upstream_state '{binding}': failed to read published exports\n{error}")]
pub struct UpstreamExportReadError {
    pub binding: String,
    pub error: BackendError,
}

/// How cleanup should report a failed state save.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SaveFailureKind {
    /// A dispatched write may have committed; reconciliation is needed.
    Unconfirmed,
    /// Report the backend's ordinary failure diagnostic.
    Failed,
}

/// Errors that can occur when interacting with a state backend
#[derive(Debug, Error)]
pub enum BackendError {
    /// The transport could not confirm the outcome of a dispatched state PUT.
    #[error("{error}")]
    UnconfirmedStateSave { error: Box<BackendError> },
    #[error(transparent)]
    GitHub(#[from] crate::GitHubError),
    #[error(transparent)]
    GitHubUrl(#[from] crate::backends::GitHubUrlError),
    #[error(transparent)]
    UpstreamExportRead(Box<UpstreamExportReadError>),
    /// The state is locked by another process
    #[error(
        "State is locked by {who} (lock ID: {lock_id}, operation: {operation}, last updated {last_updated}, expires {expires}).",
        last_updated = format_lock_last_updated(.last_updated),
        expires = format_lock_expiry(.expires)
    )]
    Locked {
        lock_id: String,
        who: String,
        operation: String,
        /// Time of the lock's last acquisition or renewal.
        last_updated: DateTime<Utc>,
        expires: DateTime<Utc>,
    },

    /// The lock was not found (for release/force-unlock operations)
    #[error("Lock not found: {0}")]
    LockNotFound(String),

    /// Lock ID mismatch when trying to release
    #[error("Lock ID mismatch: expected {expected}, got {actual}")]
    LockMismatch { expected: String, actual: String },

    /// The caller's lock is no longer held (expired or stolen)
    #[error("Lock no longer held: {0}")]
    LockNotHeld(String),

    /// A raw backend block failed schema resolution.
    #[error(transparent)]
    InvalidConfig(#[from] crate::backend_config::BackendConfigError),

    /// Configuration error
    #[error("Backend configuration error: {0}")]
    Configuration(String),

    /// Missing S3 storage that the backend policy does not permit creating.
    #[error(transparent)]
    AutoCreateDisabled(#[from] crate::backends::S3AutoCreateDisabled),

    /// The bucket/container does not exist
    #[error("Bucket not found: {0}")]
    BucketNotFound(String),

    /// State file is corrupted or invalid
    #[error("Invalid state file: {0}")]
    InvalidState(String),

    /// Canonicalizing persisted edges must retain managed-row address shape.
    #[error(transparent)]
    InvalidDestroyDependency(#[from] carina_core::resource::NotAManagedRow),

    /// State decoding failed at a concrete backend location.
    #[error("Failed to read state at {location}: {error}")]
    StateRead {
        location: String,
        error: Box<BackendError>,
    },

    /// State JSON failed to decode at a structurally identified location.
    #[error(transparent)]
    InvalidStateJson(InvalidStateJsonError),

    /// Checked binding-address canonicalization failed, retaining its cause.
    #[error(transparent)]
    InvalidCanonicalBinding(InvalidCanonicalBindingError),

    /// An identity transformation produced a value that cannot be represented.
    #[error("Invalid state file: {context}: {error}")]
    InvalidStateIdentity {
        context: String,
        error: ResourceIdentityError,
    },

    /// A persisted state row contains an identity that cannot be matched.
    #[error("{0}")]
    InvalidResourceIdentity(InvalidResourceIdentityError),

    /// The state file predates the oldest readable format.
    #[error(
        "State file version {found} is older than supported version {supported}. Rewrite this state with carina v0.15.0 (`apply` or `state refresh`), then retry."
    )]
    StateVersionTooOld { found: u32, supported: u32 },

    /// The state file was written by a newer Carina than this binary supports
    #[error(
        "State file version {found} is newer than supported version {supported}. Please upgrade Carina."
    )]
    StateVersionTooNew { found: u32, supported: u32 },

    /// The exports were written with a newer encoding than this binary supports
    #[error(
        "Exports version {found} is newer than supported version {supported}. Please upgrade Carina."
    )]
    ExportsVersionTooNew { found: u32, supported: u32 },

    /// State lineage mismatch (prevents accidental state overwrites)
    #[error("State lineage mismatch: expected {expected}, got {actual}")]
    LineageMismatch { expected: String, actual: String },

    /// A conditional state write repeatedly lost races with other writers.
    #[error("State write failed after {attempts} conditional-write conflicts")]
    StateWriteConflict { attempts: usize },

    /// A local state address could not be pinned.
    #[error(transparent)]
    LocateLocal(#[from] crate::LocalStateLocateError),

    /// Network or I/O error
    #[error("I/O error: {0}")]
    Io(String),

    /// AWS SDK error with structured context.
    ///
    /// `AwsError` extracts the actionable fields up-front
    /// (`operation`, `bucket`/`key`, `status`/`code`, AWS-side
    /// `message`, `request_id`, `extended_request_id`) so the
    /// renderer can surface them as labeled lines — see
    /// carina-rs/carina#3235. The legacy `cause[N]:` chain that
    /// collapsed everything behind SDK-internal scaffolding is
    /// gone; transport-level diagnostics (DNS / TLS / timeout) that
    /// produce no HTTP response are preserved via a `cause:` line
    /// appended to the structured output.
    #[error("{}", aws_err_display(.0))]
    Aws(Box<AwsError>),

    /// Serialization/deserialization error
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// A persisted backend address cannot be reconstructed by this release.
    #[error("{message}")]
    UnreadableBackendAddress {
        message: String,
        error: Box<BackendError>,
    },
}

impl From<InvalidResourceIdentityError> for BackendError {
    fn from(error: InvalidResourceIdentityError) -> Self {
        Self::InvalidResourceIdentity(error)
    }
}

/// Structured context attached to a [`BackendError::Aws`].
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
        Self {
            operation,
            bucket: None,
            key: None,
            status,
            code,
            aws_message,
            request_id,
            extended_request_id,
            source: Box::new(err),
        }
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

impl BackendError {
    /// Classify cleanup save failures without inspecting rendered diagnostics.
    /// Keep this match exhaustive so new backend failures require a decision.
    pub fn save_failure_kind(&self) -> SaveFailureKind {
        match self {
            Self::UnconfirmedStateSave { .. } => SaveFailureKind::Unconfirmed,
            Self::StateRead { error, .. } | Self::UnreadableBackendAddress { error, .. } => {
                error.save_failure_kind()
            }
            Self::UpstreamExportRead(error) => error.error.save_failure_kind(),
            Self::GitHub(_)
            | Self::GitHubUrl(_)
            | Self::Locked { .. }
            | Self::LockNotFound(_)
            | Self::LockMismatch { .. }
            | Self::LockNotHeld(_)
            | Self::InvalidConfig(_)
            | Self::Configuration(_)
            | Self::AutoCreateDisabled(_)
            | Self::BucketNotFound(_)
            | Self::InvalidState(_)
            | Self::InvalidDestroyDependency(_)
            | Self::InvalidStateJson(_)
            | Self::InvalidCanonicalBinding(_)
            | Self::InvalidStateIdentity { .. }
            | Self::InvalidResourceIdentity(_)
            | Self::StateVersionTooOld { .. }
            | Self::StateVersionTooNew { .. }
            | Self::ExportsVersionTooNew { .. }
            | Self::LineageMismatch { .. }
            | Self::StateWriteConflict { .. }
            | Self::LocateLocal(_)
            | Self::Io(_)
            | Self::Aws(_)
            | Self::Serialization(_) => SaveFailureKind::Failed,
        }
    }

    /// Create a Locked error from a LockInfo
    pub fn locked(lock: &LockInfo) -> Self {
        Self::Locked {
            lock_id: lock.id().to_owned(),
            who: lock.who().to_owned(),
            operation: lock.operation().to_owned(),
            last_updated: lock.last_updated(),
            expires: lock.expires(),
        }
    }

    /// Create a configuration error
    pub fn configuration(message: impl Into<String>) -> Self {
        Self::Configuration(message.into())
    }

    pub(crate) fn invalid_canonical_binding(
        binding: AbsoluteBindingAddress,
        error: serde_json::Error,
    ) -> Self {
        Self::InvalidCanonicalBinding(InvalidCanonicalBindingError {
            binding,
            state_location: None,
            source: error,
        })
    }

    /// Attach the concrete backend location to state-row validation errors.
    pub fn with_state_location(mut self, location: &DisplayPath) -> Self {
        if let Self::InvalidResourceIdentity(error) = &mut self {
            error.set_state_location(location.to_string());
        }
        self
    }

    /// Attach a backend location while retaining the typed decoding error.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::paths::CanonicalPath;
    /// use carina_state::BackendError;
    /// let path = CanonicalPath::new(".").unwrap();
    /// BackendError::InvalidState("invalid JSON".into()).with_state_read_location(&path);
    /// ```
    pub fn with_state_read_location(self, location: &DisplayPath) -> Self {
        self.with_state_read_location_text(location.to_string())
    }

    /// Remote locations are URLs, separate from filesystem display paths.
    pub(crate) fn with_state_read_remote_location(self, location: &str) -> Self {
        self.with_state_read_location_text(location.to_string())
    }

    fn with_state_read_location_text(self, location: String) -> Self {
        match self {
            Self::InvalidResourceIdentity(mut error) => {
                error.set_state_location(location);
                Self::InvalidResourceIdentity(error)
            }
            Self::InvalidStateJson(mut error) => {
                error.set_state_location(location);
                Self::InvalidStateJson(error)
            }
            Self::InvalidCanonicalBinding(mut error) => {
                error.state_location = Some(location);
                Self::InvalidCanonicalBinding(error)
            }
            error => Self::StateRead {
                location,
                error: Box::new(error),
            },
        }
    }

    /// Return the typed resource-identity error, including through upstream read context.
    pub fn invalid_resource_identity(&self) -> Option<&InvalidResourceIdentityError> {
        match self {
            Self::InvalidResourceIdentity(error) => Some(error),
            Self::UpstreamExportRead(error) => error.error.invalid_resource_identity(),
            _ => None,
        }
    }
}

/// Result type for backend operations
pub type BackendResult<T> = Result<T, BackendError>;

/// Raw state-file bytes read from a backend, with their diagnostic location.
#[derive(Debug)]
pub struct RawState {
    bytes: Vec<u8>,
    location: StateReadLocation,
}

#[derive(Debug)]
enum StateReadLocation {
    File(DisplayPath),
    Remote(String),
}

impl RawState {
    /// Construct a raw state read from backend-owned bytes.
    pub fn new(bytes: Vec<u8>, display_location: &DisplayPath) -> Self {
        Self {
            bytes,
            location: StateReadLocation::File(display_location.clone()),
        }
    }

    /// Construct a raw read from a remote backend URL.
    pub(crate) fn remote(bytes: Vec<u8>, url: String) -> Self {
        Self {
            bytes,
            location: StateReadLocation::Remote(url),
        }
    }

    /// Serialize an in-memory state with the canonical state writer encoding.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn from_state(
        state: &StateFile,
        display_location: impl Into<String>,
    ) -> BackendResult<Self> {
        state
            .validate_unique_identities()
            .map_err(BackendError::InvalidState)?;
        let bytes = carina_core::utils::pretty_with_newline_bytes(state)
            .map_err(|error| BackendError::Serialization(error.to_string()))?;
        Ok(Self::remote(bytes, display_location.into()))
    }

    /// Borrow the state-file bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn locate_error(&self, error: BackendError) -> BackendError {
        match &self.location {
            StateReadLocation::File(path) => error.with_state_read_location(path),
            StateReadLocation::Remote(url) => error.with_state_read_remote_location(url),
        }
    }
}

/// Whether state storage is ready, can be provisioned by S3, or needs an
/// external action. Only the S3 backend can issue a provisioning capability.
#[derive(Debug)]
pub enum StorageReadiness {
    Ready,
    Provisionable(crate::backends::S3Bootstrap),
    Unavailable(StorageUnavailable),
}

impl StorageReadiness {
    /// Discard provisioning authority while retaining read-only metadata.
    pub fn into_status(self) -> StorageReadinessStatus {
        match self {
            Self::Ready => StorageReadinessStatus::Ready,
            Self::Provisionable(bootstrap) => {
                StorageReadinessStatus::Provisionable(bootstrap.into_info())
            }
            Self::Unavailable(unavailable) => StorageReadinessStatus::Unavailable(unavailable),
        }
    }
}

/// Read-only readiness information. S3 metadata has no creation operation and
/// cannot be converted back into a provisioning capability.
#[derive(Debug)]
pub enum StorageReadinessStatus {
    Ready,
    Provisionable(crate::backends::S3BootstrapInfo),
    Unavailable(StorageUnavailable),
}

/// Storage the backend cannot provision. Retains the original diagnostic
/// without granting any creation authority.
#[derive(Debug, Error)]
#[error(transparent)]
pub struct StorageUnavailable {
    error: BackendError,
}

impl StorageUnavailable {
    pub fn new(error: BackendError) -> Self {
        Self { error }
    }

    /// Whether inspection confirmed that the storage does not exist.
    pub fn is_missing(&self) -> bool {
        matches!(
            &self.error,
            BackendError::AutoCreateDisabled(_) | BackendError::BucketNotFound(_)
        )
    }

    pub fn into_error(self) -> BackendError {
        self.error
    }
}

/// Trait for state storage backends
///
/// This trait defines the interface for storing and retrieving state files,
/// as well as managing locks for concurrent access control.
///
/// Acquiring a lock or writing state requires a cleanup obligation:
///
/// ```compile_fail
/// use carina_state::StateBackend;
/// async fn bypass(backend: &dyn StateBackend) {
///     backend.acquire_lock("apply").await.unwrap();
/// }
/// ```
///
/// ```compile_fail
/// use carina_state::{StateBackend, StateFile};
/// async fn bypass(backend: &dyn StateBackend, state: &StateFile) {
///     backend.write_state(state).await.unwrap();
/// }
/// ```
///
/// Lock metadata alone cannot authorize a locked state write:
///
/// ```compile_fail
/// use carina_state::{StateBackend, StateFile, LockInfo};
/// async fn bypass(backend: &dyn StateBackend, state: &StateFile, lock: &LockInfo) {
///     backend.write_state_locked(state, lock).await.unwrap();
/// }
/// ```
///
/// A bare backend cannot enter cancellation cleanup without a publication permit:
///
/// ```compile_fail
/// use carina_state::{StateBackend, StateFile};
/// async fn bypass(backend: &dyn StateBackend, state: &StateFile) {
///     backend.write_state_for_cleanup(state).await.unwrap();
/// }
/// ```
///
/// ```compile_fail
/// use carina_state::{StateBackend, StateFile, LockInfo};
/// async fn bypass(backend: &dyn StateBackend, state: &StateFile, lock: &LockInfo) {
///     backend.write_state_locked_for_cleanup(state, lock).await.unwrap();
/// }
/// ```
///
/// ```compile_fail
/// use carina_state::{StateBackend, LockInfo};
/// async fn bypass(backend: &dyn StateBackend, lock: &LockInfo) {
///     backend.release_lock_for_cleanup(lock).await.unwrap();
/// }
/// ```
#[async_trait]
pub trait StateBackend: Send + Sync {
    /// Cleanup limits selected explicitly by each backend's type or configuration.
    fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget;

    /// Read the current state document, rejecting every other state version.
    async fn read_state(&self) -> BackendResult<Option<StateFile>>;

    /// Read the raw state-file bytes without applying a decoding policy.
    ///
    /// Published-exports consumers pass this result through the crate-level
    /// [`read_published_exports`] function, so backend implementations cannot
    /// substitute the full state-version gate.
    async fn read_state_bytes(&self) -> BackendResult<Option<RawState>>;

    /// Write the state to the backend
    ///
    /// The state's serial number should be incremented before calling this
    async fn write_state(
        &self,
        state: &StateFile,
        section: &carina_core::shutdown::CleanupSection,
    ) -> BackendResult<()>;

    /// Acquire a lock for the given operation
    ///
    /// This should fail if a lock is already held by another process
    /// (unless the existing lock has expired)
    async fn acquire_lock(
        &self,
        operation: &str,
        section: carina_core::shutdown::CleanupSection,
    ) -> BackendResult<crate::HeldLock>;

    /// Release a previously acquired lock
    ///
    /// This should verify that the lock being released matches the provided lock info
    async fn release_lock(&self, lock: &crate::HeldLock) -> BackendResult<()>;

    /// Renew a lock by refreshing its expiration timestamp.
    ///
    /// Returns an updated `HeldLock` with a fresh TTL. The caller must verify
    /// that the on-disk lock still belongs to it; if the lock was stolen the
    /// method returns `LockNotHeld`.
    async fn renew_lock(&self, lock: &crate::HeldLock) -> BackendResult<crate::HeldLock>;

    /// Write state after verifying the caller still holds the lock.
    ///
    /// This prevents silent state corruption when a lock has expired and been
    /// acquired by another process.
    async fn write_state_locked(
        &self,
        state: &StateFile,
        lock: &crate::HeldLock,
    ) -> BackendResult<()>;

    /// Write state during cancellation cleanup.
    ///
    /// Remote backends override this entry point with the fixed, short
    /// operation budget needed by the process shutdown deadline. The default
    /// preserves the normal write contract for local and test backends.
    async fn write_state_for_cleanup(
        &self,
        state: &StateFile,
        _permit: &crate::CleanupPermit<'_>,
        section: &carina_core::shutdown::CleanupSection,
    ) -> BackendResult<()> {
        self.write_state(state, section).await
    }

    /// Renew ownership and write state during cancellation cleanup.
    ///
    /// The default preserves the lock protocol. Remote backends may collapse
    /// redundant ownership reads, but must renew or otherwise establish an
    /// exclusive lease before writing state.
    async fn write_state_locked_for_cleanup(
        &self,
        state: &StateFile,
        lock: &crate::HeldLock,
        _permit: &crate::CleanupPermit<'_>,
    ) -> BackendResult<()> {
        let renewed = self.renew_lock(lock).await?;
        self.write_state_locked(state, &renewed).await
    }

    /// Release a lock during cancellation cleanup using a bounded remote path.
    async fn release_lock_for_cleanup(
        &self,
        lock: &crate::HeldLock,
        _permit: &crate::CleanupPermit<'_>,
    ) -> BackendResult<()> {
        self.release_lock(lock).await
    }

    /// Force release a lock by its ID
    ///
    /// This is an administrative operation that should be used with caution
    async fn force_unlock(&self, lock_id: &str) -> BackendResult<()>;

    /// Inspect storage without creating it.
    ///
    /// Return `Err` when the inspection itself fails, for example because of an
    /// API, transport, or authentication failure. Return `Unavailable` when the
    /// inspection confirms that storage is absent or unusable and Carina cannot
    /// create it. Only S3 returns `Provisionable`.
    async fn storage_readiness(&self) -> BackendResult<StorageReadiness>;
}

/// Read published exports through the version-independent exports decoder.
///
/// This is a free function rather than a [`StateBackend`] method so a backend
/// cannot replace the exports-only decoder with [`StateBackend::read_state`].
pub async fn read_published_exports(
    backend: &dyn StateBackend,
) -> BackendResult<Option<PublishedExports>> {
    let Some(raw_state) = backend.read_state_bytes().await? else {
        return Ok(None);
    };
    let exports = PublishedExports::from_state_bytes(raw_state.bytes())
        .map_err(|error| raw_state.locate_error(error))?;
    Ok(Some(exports))
}

/// Backend type identifier for S3 remote state.
pub const S3_BACKEND_TYPE: &str = "s3";

/// Backend type identifier for local filesystem state.
pub const LOCAL_BACKEND_TYPE: &str = "local";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend_config::{BackendConfig, BackendConfigError};
    use crate::lock::LockInfo;

    #[test]
    fn storage_readiness_status_preserves_ready_and_unavailable() {
        match StorageReadiness::Ready.into_status() {
            StorageReadinessStatus::Ready => {}
            StorageReadinessStatus::Provisionable(_) => panic!("ready storage cannot provision"),
            StorageReadinessStatus::Unavailable(error) => panic!("storage is ready: {error}"),
        }

        let unavailable = StorageUnavailable::new(BackendError::Configuration(
            "Create the repository and branch before using this backend".to_owned(),
        ));
        match StorageReadiness::Unavailable(unavailable).into_status() {
            StorageReadinessStatus::Ready => panic!("unavailable storage cannot become ready"),
            StorageReadinessStatus::Provisionable(_) => {
                panic!("unavailable storage cannot gain provisioning authority")
            }
            StorageReadinessStatus::Unavailable(unavailable) => {
                let BackendError::Configuration(message) = unavailable.into_error() else {
                    panic!("unavailable storage must retain the original error type")
                };
                assert_eq!(
                    message,
                    "Create the repository and branch before using this backend"
                );
            }
        }
    }

    #[test]
    fn round3_upstream_read_preserves_legacy_identity_classification() {
        let error = BackendError::UpstreamExportRead(Box::new(UpstreamExportReadError {
            binding: "orgs".into(),
            error: BackendError::InvalidResourceIdentity(InvalidResourceIdentityError::new(
                0,
                "mock".into(),
                "test.resource".into(),
                None,
                ResourceIdentityError::Empty,
            )),
        }));
        let identity = error
            .invalid_resource_identity()
            .expect("upstream reads retain the typed legacy-state recovery classifier");
        assert_eq!(identity.identity_error(), &ResourceIdentityError::Empty);
        assert!(
            identity
                .render_with_plan_command("carina plan downstream")
                .contains("Run `carina plan downstream`")
        );
    }

    #[test]
    fn round1_3_upstream_export_read_retains_typed_backend_error_with_terminal_display() {
        let error = BackendError::UpstreamExportRead(Box::new(UpstreamExportReadError {
            binding: "orgs".into(),
            error: BackendError::Io("read-marker".into()),
        }));
        assert!(std::error::Error::source(&error).is_none());
        assert_eq!(
            error.to_string(),
            "upstream_state 'orgs': failed to read published exports\nI/O error: read-marker"
        );
        let BackendError::UpstreamExportRead(read) = error else {
            panic!("upstream read context must remain typed");
        };
        assert!(matches!(read.error, BackendError::Io(message) if message == "read-marker"));
    }

    #[test]
    fn test_backend_error_locked() {
        let lock = LockInfo::new("apply");
        let error = BackendError::locked(&lock);

        match error {
            BackendError::Locked {
                lock_id,
                who,
                operation,
                last_updated,
                expires,
            } => {
                assert_eq!(lock_id, lock.id());
                assert_eq!(who, lock.who());
                assert_eq!(operation, "apply");
                assert_eq!(last_updated, lock.last_updated());
                assert_eq!(expires, lock.expires());
            }
            _ => panic!("Expected Locked error"),
        }
    }

    #[test]
    fn test_backend_error_locked_display_includes_utc_times() {
        let lock = LockInfo::from_json_str(
            r#"{
                "id": "lock-123",
                "who": "another process",
                "operation": "apply",
                "created": "2026-11-15T17:12:03.123456+09:00",
                "expires": "2026-11-15T18:12:03.987654+09:00"
            }"#,
        )
        .unwrap();

        assert_eq!(
            BackendError::locked(&lock).to_string(),
            "State is locked by another process (lock ID: lock-123, operation: apply, last updated 2026-11-15T08:12:03Z, expires 2026-11-15T09:12:04Z)."
        );
    }

    #[test]
    fn test_backend_error_display() {
        let error = BackendError::BucketNotFound("my-bucket".to_string());
        assert_eq!(error.to_string(), "Bucket not found: my-bucket");
    }

    #[test]
    fn backend_config_error_conversion_preserves_each_terminal_attribute_diagnostic() {
        let raw = carina_core::parser::parse_file(
            r#"backend s3 {
                bucket = "state"
                key = "state.json"
                region = true
                encrypt = "yes"
            }"#,
            std::path::Path::new("backend.crn"),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let config_error = BackendConfig::try_from(raw.backend.as_ref().unwrap()).unwrap_err();
        let expected = config_error.to_string();

        let BackendConfigError::Invalid(attribute_errors) = &config_error else {
            panic!("expected attribute errors, got {config_error:?}");
        };
        for attribute_error in attribute_errors.errors() {
            assert!(std::error::Error::source(attribute_error).is_none());
            let detail = attribute_error.to_string();
            assert_eq!(expected.matches(&detail).count(), 1, "{expected}");
        }
        assert!(
            std::error::Error::source(attribute_errors).is_none(),
            "the aggregate must not repeat an arbitrary first attribute in error-chain renderers"
        );

        let error = BackendError::from(config_error);

        assert_eq!(error.to_string(), expected);
        let BackendError::InvalidConfig(config_source) = &error else {
            panic!("BackendConfigError must remain typed, got {error:?}");
        };
        assert!(
            std::error::Error::source(config_source).is_none(),
            "the aggregate display must not be repeated in the source chain"
        );
        assert!(
            std::error::Error::source(&error).is_none(),
            "the terminal BackendError must not repeat the aggregate display"
        );
    }

    #[test]
    fn test_backend_config_resolves_parser_context() {
        use carina_core::resource::{ConcreteValue, Value};

        let provider_context: carina_core::parser::BackendConfig =
            carina_core::parser::BackendConfig {
                backend_type: "s3".to_string(),
                attributes: [
                    (
                        "bucket".to_string(),
                        Value::Concrete(ConcreteValue::String("my-bucket".into())),
                    ),
                    (
                        "key".to_string(),
                        Value::Concrete(ConcreteValue::String("state.json".into())),
                    ),
                ]
                .into_iter()
                .map(|(key, value)| {
                    (
                        key,
                        carina_core::resource::PublicValue::admit(value).unwrap(),
                    )
                })
                .collect(),
                attribute_spans: Default::default(),
            };

        let state_config = BackendConfig::try_from(&provider_context).unwrap();
        let BackendConfig::S3(settings) = state_config else {
            panic!("expected s3 backend")
        };
        assert_eq!(settings.bucket(), "my-bucket");
        assert_eq!(settings.key(), "state.json");
    }

    // carina-rs/carina#2603: BackendError::Aws must surface the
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
        let err = BackendError::Aws(Box::new(aws));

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
        let err = BackendError::Aws(Box::new(aws));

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
        let err = BackendError::Aws(Box::new(aws));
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
        let err = BackendError::Aws(Box::new(aws));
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
        let err = BackendError::Aws(Box::new(aws));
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
        let err = BackendError::Aws(Box::new(aws));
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
        let err = BackendError::Aws(Box::new(aws));
        let rendered = err.to_string();
        assert!(rendered.contains("bucket: my-bucket"));
        assert!(
            !rendered.contains("key:"),
            "no key was set; the key line must be omitted. got:\n{}",
            rendered
        );
    }
}
