//! Carina State Management
//!
//! This crate provides state management for the Carina infrastructure tool.
//! It supports storing infrastructure state locally, in S3, and in GitHub
//! with locking support for safe concurrent access.
//!
//! # Overview
//!
//! The state management system consists of:
//!
//! - **StateFile**: The main state structure containing all managed resources
//! - **StateBackend**: A trait for state storage backends (S3, GCS, local, etc.)
//! - **LockInfo**: Information about state locks for concurrent access control
//!
//! # Example
//!
//! ```ignore
//! use carina_core::parser::BackendConfig as ParserBackendConfig;
//! use carina_core::resource::{ConcreteValue, Value};
//! use carina_state::{BackendSelection, MutationBackendSelection};
//! use std::path::Path;
//!
//! let raw_config = ParserBackendConfig {
//!     backend_type: "s3".to_string(),
//!     attributes: [
//!         ("bucket".to_string(), Value::Concrete(ConcreteValue::String("my-state-bucket".into()))),
//!         ("key".to_string(), Value::Concrete(ConcreteValue::String("infra/prod/carina.state".into()))),
//!         ("region".to_string(), Value::Concrete(ConcreteValue::String("ap-northeast-1".into()))),
//!     ].into_iter().collect(),
//!     attribute_spans: Default::default(),
//! };
//! let selected = BackendSelection::verified_for_mutation(Path::new("."), Some(&raw_config))?;
//! let MutationBackendSelection::Verified(selected) = selected else {
//!     // Initialize or migrate the backend lock before mutating state.
//!     return Err("backend is not ready for mutation".into());
//! };
//! // `shutdown` is supplied by the enclosing command supervisor.
//! let backend = selected.resolve(&shutdown).await?;
//!
//! // Acquire lock before modifying state
//! let section = shutdown.enter_cleanup_section()?;
//! let lock = backend.acquire_lock("apply", section).await?;
//!
//! // Read current state
//! let mut state = backend.read_state().await?.unwrap_or_default();
//!
//! // ... modify resources ...
//!
//! // Write updated state
//! state.increment_serial();
//! backend.write_state_locked(&state, &lock).await?;
//!
//! // Release lock
//! backend.release_lock(&lock).await?;
//! ```

#![deny(clippy::iter_over_hash_type)]

pub mod backend;
mod backend_config;
pub mod backend_lock;
mod backend_selection;
pub mod backends;
mod heartbeat;
pub mod lock;
mod refresh;
pub mod state;
pub use refresh::{
    PreparedRows, RefreshRows, RefreshTarget, RefreshableCurrent, RefreshableDeposed,
    RefreshableOrphan, RefreshableOrphans, RemovedRows, ResolvedRemovedClaims,
};

// Re-export main types for convenience
pub use backend::{
    BackendError, BackendResult, InvalidResourceIdentityError, LOCAL_BACKEND_TYPE, RawState,
    S3_BACKEND_TYPE, SaveFailureKind, StateBackend, StateWritten, StorageReadiness,
    StorageReadinessStatus, StorageUnavailable, read_published_exports,
};
pub use backend_config::{
    BackendAttributeError, BackendConfig, BackendConfigError, BackendConfigErrors, GitBranch,
    GitHubBackendSettings, LeasePath, LocalBackendSettings, LocalStateLocateError, RepositorySlug,
    S3BackendSettings, StatePath,
};
pub use backend_lock::BackendLock;
pub use backend_selection::{
    BackendConfigurationSource, BackendDrift, BackendDriftStatus, BackendSelection,
    BucketDeleteBackendSelection, BucketDeleteSelectionError, CleanupPermit, MigrationBackends,
    MutationBackendSelection, PublishedBackend, ReadBackendOrigin, ReadBackendSelection,
    ResolvedReadBackend, VerifiedMutationBackendSelection, inspect_backend_drift,
};
pub use backends::{
    GitHubBackend, GitHubError, LocalBackend, S3AutoCreate, S3AutoCreateDisabled, S3Bootstrap,
    S3BootstrapInfo, StateUrl, anchored_local_path, load_encoded_published_exports_from_url,
    load_state_from_url,
};
#[cfg(any(test, feature = "test-utils"))]
pub use backends::{local_backend_for_test, s3_backend_for_test};
pub use heartbeat::{HeartbeatGuard, LockHeartbeat, LockLost, LockedStateWriter};
pub use lock::{HeldLock, LockInfo};
pub use state::{
    CreateRowResources, CurrentInstance, DependencyTargetRows, DeposedAttributes, DeposedInstance,
    DeposedKey, DuplicateCreateResource, ImportTargetDisposition, InFlightResource, LoadedOrphans,
    NameOverride, NotOutcomeUnknown, NotOutcomeUnknownKind, ObservationStateAuthority,
    ObservedStateFile, OutcomeUnknownRow, PrefixReconciliationError, PreparedStateWrite,
    PublishedExports, ResourceState, ResourceStateEncodingError, ResourceStateWrite, RowBasis,
    StateFile, UnknownCreateResource, load_state, load_state_bytes,
};

#[cfg(any(test, feature = "test-utils"))]
#[path = "../../carina-core/tests/support/provider_text.rs"]
mod provider_text_fixtures;
