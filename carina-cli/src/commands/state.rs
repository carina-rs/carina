use crate::wiring::AddressedDataSourceReadInputs;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::output_style::Colorize;
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use futures::stream::{FuturesUnordered, StreamExt};

use carina_core::config_loader::load_configuration_for_bootstrap;
#[cfg(test)]
use carina_core::config_loader::load_configuration_with_config;
use carina_core::data_source_value::DataSourceValue;
#[cfg(test)]
use carina_core::deps::sort_resources_by_dependencies;
use carina_core::differ::{Orphan, Orphans, into_all_prior_states, lift_prior_state_enum_leaves};
use carina_core::effect::Effect;
use carina_core::executor::UnresolvedDataSourceInput;
use carina_core::parser::{ProviderContext, ResourceTypePath, StateBlockAddress};
#[cfg(test)]
use carina_core::plan::Plan;
use carina_core::plan::{
    CreateOutcomeUnknownAbsentResolution, create_outcome_unknown_absent_resolution,
};
#[cfg(test)]
use carina_core::provider::AppliedIdentifier;
use carina_core::provider::{
    self as provider_mod, HostError, HostNormalizer, HostProvider, InFlightCreate,
    PersistedAttributes, ProviderRouter, RawSavedAttrs, UnknownCreateOutcome,
};
use carina_core::resource::{
    Current, DataSource, ResolvedDataSource, ResolvedResource, ResolvedResourceId, ResourceId,
    ResourceIdentity, SnapshotState,
};
#[cfg(test)]
use carina_core::resource::{State, Value};
use carina_core::shutdown::{
    CleanupInterrupted, LoopShutdownPhase, LoopStep, ShutdownPhase, ShutdownToken,
};
use carina_core::value::RenderedKey;
#[cfg(test)]
use carina_state::LockInfo;
use carina_state::lock::format_lock_expiry;
use carina_state::{
    BackendConfig as StateBackendConfig, BackendError, BackendSelection, DeposedKey, LoadedOrphans,
    ResourceState, RowBasis, StateBackend, StateFile, StateUrl, load_state_from_url,
};

use super::{
    BackendLockRequirement, DriftCommand, ReadBackendWarningPolicy, resolve_backend_for_read,
    verify_for_mutation,
};
use crate::commands::plan::{
    ReadOnlyProviderInputs, load_and_resolve_read_only_provider_configs,
    load_and_resolve_refresh_provider_configs,
};
use crate::commands::shared::finalize::{FinalizationContext, release_lock_after_execute};
use crate::commands::shared::lock_heartbeat::{StateLock, StateLockMode, StateLockRef};
use crate::commands::shared::progress::{
    ProgressBackend, ProgressSink, RefreshPhase, emit_newline_on_interrupt,
};
use crate::commands::shared::state_writeback::{NoProviderWrites, SkippedExports};
use crate::commands::state_output::{StateShowCurrentKind, StateShowDocument, StateShowResource};
use crate::cursor::CursorReveal;
use crate::error::AppError;
use crate::wiring::{
    ProviderLoad, ValidatedConfig, get_read_only_provider_with_ctx,
    prepare_default_provider_construction, refresh_loaded_orphan_with_retry,
};
use carina_core::hint::ProjectCommand;

/// Convert a lock acquisition error into an `AppError`.
///
/// For `Locked` errors, explains interrupted runs and includes a `force-unlock` hint.
/// All other backend errors are passed through as `AppError::Backend`.
pub fn map_lock_error(e: BackendError, project_dir: &Path) -> AppError {
    match &e {
        BackendError::Locked {
            lock_id, expires, ..
        } => {
            let message = e.to_string();
            let expires = format_lock_expiry(expires);
            AppError::Config(format!(
                "{message}\n\
                 A previous run may have been stopped before it released the lock (for example, a CI job cancelled during cleanup); if so, the lock expires on its own at {expires}.\n\
                 If no other run is using this state, run: `{}`",
                ProjectCommand::new("force-unlock", project_dir).with_argument(lock_id.as_str())
            ))
        }
        _ => AppError::Backend(e),
    }
}

fn format_deferred_state_refresh_warning(
    resource: &DataSource,
    unresolved: &[UnresolvedDataSourceInput],
) -> String {
    let mut refs = unresolved
        .iter()
        .flat_map(UnresolvedDataSourceInput::diagnostic_references)
        .collect::<Vec<_>>();
    if refs.is_empty() {
        refs.extend(
            resource
                .dependencies
                .value_bindings
                .iter()
                .map(ToString::to_string),
        );
    }
    let refs = if refs.is_empty() {
        "unknown input dependency".to_string()
    } else {
        refs.join(", ")
    };
    format!(
        "Warning: skipped refreshing data source {} because its inputs depend on \
         missing or deferred state bindings: {refs}",
        resource.id
    )
}

/// Read local state file for shell completion.
///
/// Tries `carina.state.json` in the current directory. Missing or invalid files
/// degrade silently to no candidates. Unsupported state versions print the
/// version-gate error and produce no candidates.
fn read_local_state_for_completion() -> Option<StateFile> {
    let path = carina_core::paths::ResolvedPath::new("carina.state.json").ok()?;
    let contents = path.read_to_string().ok()?;
    match parse_local_state_for_completion(&contents) {
        Ok(state) => Some(state),
        Err(
            e @ (BackendError::StateVersionTooOld { .. } | BackendError::StateVersionTooNew { .. }),
        ) => {
            eprintln!("{e}");
            None
        }
        Err(_) => None,
    }
}

fn parse_local_state_for_completion(contents: &str) -> Result<StateFile, BackendError> {
    carina_state::load_state(contents)
}

/// Shell completion function for `state lookup` queries.
///
/// Delegates to [`complete_state_lookup_from`], which completes resource
/// bindings/names (including module-prefixed bindings such as
/// `r.distribution`) and their attributes.
fn complete_state_lookup(current: &OsStr) -> Vec<CompletionCandidate> {
    let current = match current.to_str() {
        Some(s) => s,
        None => return vec![],
    };

    let state = match read_local_state_for_completion() {
        Some(s) => s,
        None => return vec![],
    };

    complete_state_lookup_from(&state, current)
}

/// Compute completion candidates from a state file and a partial query string.
///
/// Two candidate spaces are produced (carina#3338):
///
/// - **Resource bindings / identities**: surface every binding the state
///   carries — module-prefixed (`r.distribution`) shows up as one
///   candidate, just like `state list` already prints it. No splitting
///   on `.`; matched by `starts_with(current)`. (Top-level identities
///   with no binding fall back to `rs.identity`.)
/// - **Resource attributes**: once a resource address and `.` are present,
///   surface the persisted attribute names on that resource.
fn complete_state_lookup_from(state: &StateFile, current: &str) -> Vec<CompletionCandidate> {
    // Attribute completion for a known resource: `<binding>.<attr>`.
    // Use the address resolver so module-prefixed bindings ride the
    // same longest-prefix rule as `format_state_lookup`.
    if let Some((before_dot, _)) = current.rsplit_once('.')
        && let Some((rs, _)) = resolve_resource_address(state, before_dot)
    {
        let persisted = rs.persisted_attributes();
        return persisted
            .into_iter()
            .flat_map(PersistedAttributes::keys)
            .filter(|key| {
                let full = format!("{}.{}", before_dot, key);
                full.starts_with(current)
            })
            .map(|key| CompletionCandidate::new(format!("{}.{}", before_dot, key)))
            .collect();
    }

    // Top-level resource bindings and identities.
    let mut candidates: Vec<CompletionCandidate> = Vec::new();
    for rs in state.resources() {
        let display_name = rs
            .binding
            .as_ref()
            .map(|binding| binding.as_str())
            .unwrap_or(rs.identity.as_str());
        if display_name.starts_with(current) {
            candidates.push(CompletionCandidate::new(display_name));
        }
    }
    candidates
}

#[derive(clap::Subcommand)]
pub enum StateCommands {
    /// Delete the state bucket and everything in it (asks for the bucket name unless --force is given)
    BucketDelete {
        /// Name of the bucket to delete
        bucket_name: String,

        /// Force deletion without confirmation
        #[arg(long)]
        force: bool,

        /// Path to directory containing backend configuration
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Refresh state from cloud providers without planning or applying
    Refresh {
        /// Path to directory containing .crn files
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Enable/disable state locking (default: true)
        #[arg(long, default_value = "true", action = clap::ArgAction::Set)]
        lock: bool,
    },

    /// Forget a create-outcome-unknown row after confirming the resource is absent
    Forget {
        /// Namespaced resource type, for example awscc.ec2.Vpc
        resource_type: String,

        /// Resource identity
        identity: String,

        /// Skip confirmation prompt (auto-approve)
        #[arg(long)]
        auto_approve: bool,

        /// Path to directory containing backend configuration
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// List all managed resources from the state file
    List {
        /// Path to directory containing .crn files (defaults to ".").
        /// Mutually exclusive with --state-url.
        path: Option<PathBuf>,

        /// Read state directly from a URL, bypassing .crn / backend
        /// resolution. Accepts github://owner/repo/path?branch=name,
        /// s3://bucket/key, file://path, or a bare
        /// local path. Mutually exclusive with [PATH].
        #[arg(long, conflicts_with = "path")]
        state_url: Option<String>,
    },
    /// Look up resource attributes from the state file
    Lookup {
        /// Query: <binding_or_name> for full resource, <binding_or_name>.<attribute> for specific attribute
        #[arg(add = ArgValueCompleter::new(complete_state_lookup))]
        query: String,

        /// Path to directory containing .crn files (defaults to ".").
        /// Mutually exclusive with --state-url.
        path: Option<PathBuf>,

        /// Read state directly from a URL, bypassing .crn / backend
        /// resolution. Accepts github://owner/repo/path?branch=name,
        /// s3://bucket/key, file://path, or a bare
        /// local path. Mutually exclusive with [PATH].
        #[arg(long, conflicts_with = "path")]
        state_url: Option<String>,

        /// Always output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show all managed resources with full attributes
    Show {
        /// Path to directory containing .crn files (defaults to ".").
        /// Mutually exclusive with --state-url.
        path: Option<PathBuf>,

        /// Read state directly from a URL, bypassing .crn / backend
        /// resolution. Accepts github://owner/repo/path?branch=name,
        /// s3://bucket/key, file://path, or a bare
        /// local path. Mutually exclusive with [PATH].
        #[arg(long, conflicts_with = "path")]
        state_url: Option<String>,

        /// Display state in interactive TUI mode
        #[arg(long)]
        tui: bool,

        /// Output state as JSON
        #[arg(long)]
        json: bool,
    },
}

impl StateCommands {
    pub fn project_dir(&self) -> Option<&Path> {
        match self {
            Self::BucketDelete { path, .. }
            | Self::Refresh { path, .. }
            | Self::Forget { path, .. } => Some(path),
            Self::List { path, state_url }
            | Self::Lookup {
                path, state_url, ..
            }
            | Self::Show {
                path, state_url, ..
            } => {
                if state_url.is_some() {
                    None
                } else {
                    Some(path.as_deref().unwrap_or_else(|| Path::new(".")))
                }
            }
        }
    }
}

/// Run state subcommands
pub async fn run_state_command(
    runtime: &crate::runtime::CommandRuntime,
    command: StateCommands,
    provider_context: &ProviderContext,
    cancel: ShutdownToken,
) -> Result<(), AppError> {
    match command {
        StateCommands::BucketDelete {
            bucket_name,
            force,
            path,
        } => run_state_bucket_delete(runtime, &bucket_name, force, &path, provider_context).await,
        StateCommands::Refresh { path, lock } => {
            run_state_refresh(runtime, &path, lock, provider_context, cancel).await
        }
        StateCommands::Forget {
            resource_type,
            identity,
            auto_approve,
            path,
        } => {
            run_state_forget(
                runtime,
                &resource_type,
                &identity,
                auto_approve,
                &path,
                provider_context,
                cancel,
            )
            .await
        }
        StateCommands::List { path, state_url } => {
            run_state_list(
                runtime,
                path.as_deref(),
                state_url.as_deref(),
                provider_context,
            )
            .await
        }
        StateCommands::Lookup {
            query,
            path,
            state_url,
            json,
        } => {
            run_state_lookup(
                runtime,
                &query,
                path.as_deref(),
                state_url.as_deref(),
                json,
                provider_context,
            )
            .await
        }
        StateCommands::Show {
            path,
            state_url,
            tui,
            json,
        } => {
            run_state_show(
                runtime,
                path.as_deref(),
                state_url.as_deref(),
                tui,
                json,
                provider_context,
            )
            .await
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateForgetConfirmation {
    Confirmed,
    Cancelled,
}

fn state_forget_address(
    namespaced_type: &str,
    identity: &str,
) -> Result<StateBlockAddress, AppError> {
    let type_path = ResourceTypePath::parse(namespaced_type).ok_or_else(|| {
        AppError::Config(format!(
            "Invalid resource type '{namespaced_type}'; expected a namespaced type such as awscc.ec2.Vpc"
        ))
    })?;
    let identity = ResourceIdentity::try_from(identity.to_owned())?;
    Ok(StateBlockAddress::new(
        type_path.provider,
        type_path.resource_type,
        identity,
    ))
}

fn display_state_forget_address(address: &StateBlockAddress) -> String {
    format!(
        "{} {}",
        address.display_type(),
        carina_core::parser::display_string_literal(address.name_str())
    )
}

fn format_state_forget_target(
    address: &StateBlockAddress,
    row: &carina_state::ResourceState,
) -> String {
    let mut lines = vec![
        format!(
            "Create-outcome-unknown row: {}",
            display_state_forget_address(address)
        ),
        "This row has no provider identifier and cannot be destroyed safely.".to_string(),
    ];
    if !row.deposed.is_empty() {
        lines.push(
            "Deposed generations that will remain tracked for deletion by the next plan:"
                .to_string(),
        );
        lines.extend(row.deposed.iter().map(|deposed| {
            format!(
                "  - identifier `{}` (generation `{}`, provider instance `{}`)",
                carina_core::provider_text::DiagnosticText::new(&deposed.identifier),
                deposed.key,
                deposed.provider_instance.as_deref().unwrap_or("default")
            )
        }));
    }
    lines.join("\n")
}

async fn confirm_state_forget<R>(
    runtime: &crate::runtime::CommandRuntime,
    reader: R,
    cancel: ShutdownToken,
    auto_approve: bool,
) -> Result<StateForgetConfirmation, AppError>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let color_mode = runtime.color_mode();
    if auto_approve {
        return Ok(StateForgetConfirmation::Confirmed);
    }

    println!(
        "{}",
        "Forget this create-outcome-unknown state row?"
            .yellow(color_mode)
            .bold(color_mode)
    );
    println!(
        "  {}",
        "Only continue after confirming that the resource does not exist. Type 'yes' to confirm."
            .yellow(color_mode)
    );
    let input = {
        let _reveal = CursorReveal::new(runtime.cursor());
        print!("\n  Enter a value: ");
        std::io::Write::flush(&mut std::io::stdout()).map_err(|error| error.to_string())?;
        let result = crate::signal::read_line_until_cancelled(reader, cancel).await;
        emit_newline_on_interrupt(&mut std::io::stdout(), &result);
        result?
    };

    if input.trim() == "yes" {
        println!();
        Ok(StateForgetConfirmation::Confirmed)
    } else {
        println!();
        println!("{}", "State forget cancelled.".yellow(color_mode));
        Ok(StateForgetConfirmation::Cancelled)
    }
}

/// Remove the recovery row for a create whose outcome is unknown.
pub async fn run_state_forget(
    runtime: &crate::runtime::CommandRuntime,
    namespaced_type: &str,
    identity: &str,
    auto_approve: bool,
    path: &Path,
    provider_context: &ProviderContext,
    cancel: ShutdownToken,
) -> Result<(), AppError> {
    let color_mode = runtime.color_mode();
    let address = state_forget_address(namespaced_type, identity)?;
    let project = carina_core::paths::ResolvedPath::new(path)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let base_dir = &project;
    let loaded = load_configuration_for_bootstrap(
        base_dir,
        provider_context,
        &carina_core::schema::SchemaRegistry::new(),
    )?;
    let backend_config = loaded
        .into_root_expanded()
        .backend
        .map(carina_core::parser::BackendConfig::into_expanded)
        .transpose()?;
    super::apply::symlink_retarget_test_barrier("CARINA_TEST_STATE_FORGET_CONFIG_HANDSHAKE_DIR")
        .await;
    let verified_backend = verify_for_mutation(
        base_dir,
        path,
        backend_config.as_ref(),
        DriftCommand::ForgetState,
    )?;
    let backend = verified_backend
        .resolve(&cancel)
        .await
        .map_err(AppError::Backend)?;

    let section = cancel.enter_cleanup_section()?;
    println!("{}", "Acquiring state lock...".cyan(color_mode));
    let lock = backend
        .acquire_lock("state forget", section)
        .await
        .map_err(|error| map_lock_error(error, path))?;
    println!("  {} Lock acquired", "✓".green(color_mode));
    let reader = tokio::io::BufReader::new(tokio::io::stdin());
    let operation = run_state_forget_locked(
        runtime,
        backend.as_ref(),
        &lock,
        &address,
        path,
        auto_approve,
        reader,
        cancel.clone(),
    )
    .await;
    let state_lock = StateLock::Held(lock);
    let release = release_lock_after_execute(
        FinalizationContext::new(&backend, path),
        state_lock.as_ref(),
    )
    .await;
    if release.is_ok() {
        println!("  {} Lock released", "✓".green(color_mode));
    }
    operation?;
    release
}

#[allow(clippy::too_many_arguments)]
async fn run_state_forget_locked<R>(
    runtime: &crate::runtime::CommandRuntime,
    backend: &dyn StateBackend,
    lock: &carina_state::HeldLock,
    address: &StateBlockAddress,
    project_dir: &Path,
    auto_approve: bool,
    reader: R,
    cancel: ShutdownToken,
) -> Result<(), AppError>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let color_mode = runtime.color_mode();
    let mut state = backend.read_state().await?.unwrap_or_default();
    let row = state
        .find_outcome_unknown(address)
        .map_err(|source| AppError::from_state_forget(source, project_dir))?;

    println!("{}", format_state_forget_target(address, row.resource()));
    if confirm_state_forget(runtime, reader, cancel, auto_approve).await?
        == StateForgetConfirmation::Cancelled
    {
        return Ok(());
    }

    match create_outcome_unknown_absent_resolution() {
        CreateOutcomeUnknownAbsentResolution::StateForget => {
            StateFile::forget(row);
        }
    }
    crate::commands::apply::save_state_locked(backend, lock, &mut state).await?;
    println!(
        "{} {}",
        "Forgot create-outcome-unknown current instance:"
            .green(color_mode)
            .bold(color_mode),
        display_state_forget_address(address)
    );
    Ok(())
}

/// Run force-unlock command
pub async fn run_force_unlock(
    color_mode: crate::output_style::ColorMode,
    lock_id: &str,
    path: &Path,
    provider_context: &ProviderContext,
) -> Result<(), AppError> {
    let project = carina_core::paths::ResolvedPath::new(path)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let base_dir = &project;
    let parsed = load_configuration_for_bootstrap(
        base_dir,
        provider_context,
        &carina_core::schema::SchemaRegistry::new(),
    )?
    .parsed;
    let backend_config = parsed
        .backend
        .clone()
        .map(carina_core::parser::BackendConfig::into_expanded)
        .transpose()?;

    // Administrative lock recovery uses the shared old-backend-on-drift
    // selector without emitting the read-command warning.
    println!(
        "{}",
        "Force unlocking state..."
            .yellow(color_mode)
            .bold(color_mode)
    );
    println!("Lock ID: {}", lock_id);

    match BackendSelection::force_unlock(base_dir, backend_config.as_ref(), lock_id).await {
        Ok(()) => {
            println!(
                "{}",
                "State has been successfully unlocked."
                    .green(color_mode)
                    .bold(color_mode)
            );
            Ok(())
        }
        Err(BackendError::LockNotFound(_)) => Err(AppError::Config(format!(
            "Lock with ID '{}' not found.",
            lock_id
        ))),
        Err(BackendError::LockMismatch { expected, actual }) => Err(AppError::Config(format!(
            "Lock ID mismatch. Expected '{}', found '{}'.",
            expected, actual
        ))),
        Err(e) => Err(AppError::Backend(e)),
    }
}

/// Load the state file, either from a configured backend (resolved via
/// the .crn at `path`) or from a direct URL.
///
/// `path` and `state_url` are mutually exclusive at the clap layer
/// (`conflicts_with = "path"`), so this helper trusts that at most one
/// is `Some`. When both are `None`, the existing behavior applies and
/// the path defaults to `.`.
async fn load_state_file(
    runtime: &crate::runtime::CommandRuntime,
    path: Option<&Path>,
    state_url: Option<&str>,
    provider_context: &ProviderContext,
) -> Result<Option<StateFile>, AppError> {
    let color_mode = runtime.color_mode();
    if let Some(raw) = state_url {
        let url = StateUrl::parse(raw).map_err(AppError::Backend)?;
        return load_state_from_url(&url)
            .await
            .map(Some)
            .map_err(AppError::Backend);
    }

    let default_path = PathBuf::from(".");
    let path = path.unwrap_or(&default_path);

    let project = carina_core::paths::ResolvedPath::new(path)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let base_dir = &project;
    let loaded = load_configuration_for_bootstrap(
        base_dir,
        provider_context,
        &carina_core::schema::SchemaRegistry::new(),
    )?;
    let parsed = loaded.parsed;
    let backend_config = parsed
        .backend
        .clone()
        .map(carina_core::parser::BackendConfig::into_expanded)
        .transpose()?;

    let backend = resolve_backend_for_read(
        color_mode,
        base_dir,
        path,
        backend_config.as_ref(),
        BackendLockRequirement::AllowMissing,
        ReadBackendWarningPolicy::CommandBoundary { project_dir: path },
    )
    .await?;

    backend.read_state().await.map_err(AppError::Backend)
}

fn require_state_file(state: Option<StateFile>) -> Result<StateFile, AppError> {
    state.ok_or_else(|| AppError::Config("No state file found.".to_string()))
}

/// Find a resource by binding name first, then fall back to resource
/// identity. Retained for test coverage of the precedence rule; production
/// lookup uses [`resolve_resource_address`] which generalizes this with
/// longest-prefix matching for module-prefixed bindings (carina#3338).
#[cfg(test)]
fn find_resource_by_query<'a>(state: &'a StateFile, name: &str) -> Option<&'a ResourceState> {
    // Search by binding first
    state
        .resources()
        .iter()
        .find(|r| r.binding.as_ref().map(|binding| binding.as_str()) == Some(name))
        .or_else(|| {
            // Fall back to identity
            state
                .resources()
                .iter()
                .find(|r| r.identity.as_str() == name)
        })
}

#[derive(Clone, Copy)]
enum StateCommandStateKind {
    Absent,
    Present,
    MissingIdentifier,
}

/// State-command presentation boundary for a managed current instance.
///
/// Keeping the exhaustive [`Current`] match here prevents state subcommands
/// from flattening an in-flight create into an empty attribute-bearing state.
enum StateCommandCurrent<'a> {
    State {
        state: &'a SnapshotState,
        kind: StateCommandStateKind,
    },
    CreateInFlight(&'a InFlightCreate),
    CreateOutcomeUnknown(&'a UnknownCreateOutcome),
}

impl<'a> From<&'a Current> for StateCommandCurrent<'a> {
    fn from(current: &'a Current) -> Self {
        match current {
            Current::Absent(absent) => Self::State {
                state: absent.state(),
                kind: StateCommandStateKind::Absent,
            },
            Current::Present(present) => Self::State {
                state: present.state(),
                kind: StateCommandStateKind::Present,
            },
            Current::CreateInFlight(pending) => Self::CreateInFlight(pending),
            Current::CreateOutcomeUnknown(unknown) => Self::CreateOutcomeUnknown(unknown),
            Current::MissingIdentifier(unidentified) => Self::State {
                state: unidentified.state(),
                kind: StateCommandStateKind::MissingIdentifier,
            },
        }
    }
}

fn current_for_state_command(state: &StateFile, row: &ResourceState) -> Current {
    let id = ResourceId::with_provider_identity(
        row.provider.clone(),
        row.resource_type.clone(),
        row.identity.clone(),
        row.directives.provider_instance.clone(),
    );
    state.build_state_for_resource(&id)
}

fn create_in_flight_status(pending: &InFlightCreate) -> String {
    format!("create in flight since {}", pending.started_at().as_str())
}

fn create_outcome_unknown_status(unknown: &UnknownCreateOutcome) -> String {
    format!(
        "create outcome unknown since {}; the create may have reached the cloud",
        unknown.started_at().as_str()
    )
}

/// Format state list output. Returns each line as a string.
fn format_state_list(state: &StateFile) -> Vec<String> {
    let mut lines = Vec::new();
    for rs in state.resources() {
        let display_name = rs
            .binding
            .as_ref()
            .map(|binding| binding.as_str())
            .unwrap_or(rs.identity.as_str());
        let row_prefix = format!("{}.{} {}", rs.provider, rs.resource_type, display_name);
        let current = current_for_state_command(state, rs);
        match StateCommandCurrent::from(&current) {
            StateCommandCurrent::State {
                state: _state,
                kind,
            } => match kind {
                StateCommandStateKind::Absent => {
                    lines.push(format!("{row_prefix}  (no current instance)"));
                }
                StateCommandStateKind::Present => lines.push(row_prefix.clone()),
                StateCommandStateKind::MissingIdentifier => {
                    lines.push(format!("{row_prefix}  (missing provider identifier)"));
                }
            },
            StateCommandCurrent::CreateInFlight(pending) => {
                lines.push(format!(
                    "{row_prefix}  ({})",
                    create_in_flight_status(pending)
                ));
            }
            StateCommandCurrent::CreateOutcomeUnknown(unknown) => {
                lines.push(format!(
                    "{row_prefix}  ({})",
                    create_outcome_unknown_status(unknown)
                ));
            }
        }
        for deposed in &rs.deposed {
            lines.push(format!(
                "{}  {}",
                row_prefix,
                deposed_state_marker(&deposed.key, &deposed.identifier)
            ));
        }
    }
    lines
}

fn deposed_state_marker(key: &DeposedKey, identifier: &str) -> String {
    carina_core::provider_text::DiagnosticText::new(format!("(deposed {key} {identifier})"))
        .to_string()
}

/// Run state list command
async fn run_state_list(
    runtime: &crate::runtime::CommandRuntime,
    path: Option<&Path>,
    state_url: Option<&str>,
    provider_context: &ProviderContext,
) -> Result<(), AppError> {
    let state =
        require_state_file(load_state_file(runtime, path, state_url, provider_context).await?)?;

    if state.resources().is_empty() {
        println!("No resources in state.");
        return Ok(());
    }

    for line in format_state_list(&state) {
        println!("{}", line);
    }

    Ok(())
}

/// Format lookup output for a query against a state file.
///
/// Queries are resolved in this order:
///
/// 1. **Resource binding / name**, optionally followed by an attribute:
///    `vpc`, `vpc.vpc_id`, `r.distribution`, `r.distribution.id`. The
///    binding is matched by **longest-prefix**, so module-prefixed
///    bindings (`let r = usecase { … }` → resources stored as
///    `binding = "r.distribution"`) resolve the same way `state list`
///    already displays them (carina#3338). The longest-prefix scan
///    also subsumes the previous one-level form.
/// 2. When no resource address matches, the error names the full
///    query as the operator typed it — so for a mistyped
///    `r.distribution.idd` the message is "Resource 'r.distribution.idd'
///    not found", not a stripped head.
fn format_state_lookup(
    state: &StateFile,
    query: &str,
    json_output: bool,
) -> Result<String, AppError> {
    // (1) Longest-binding-prefix match against resources.
    if let Some((rs, attribute)) = resolve_resource_address(state, query) {
        if json_output {
            return format_state_lookup_json(state, rs, attribute);
        }
        let current = current_for_state_command(state, rs);
        let value = format_resource_value(rs, &current, attribute, false)?;
        return Ok(value);
    }

    // (2) Nothing matched — report the full query so the operator
    // sees the address they typed, not a stripped head.
    Err(AppError::Config(format!(
        "Resource '{}' not found in state.",
        query
    )))
}

/// Resolve a query of the form `<binding>` or `<binding>.<attribute>`
/// against the state's resources, picking the **longest** binding that
/// matches a `<binding>` or `<binding>.<rest>` prefix of the query.
///
/// Returns `(resource, optional_attribute_name)`. The longest-prefix
/// rule lets module-prefixed bindings (`binding = "r.distribution"`)
/// resolve `r.distribution.id` → ("r.distribution", "id"), while a
/// top-level `binding = "vpc"` still resolves `vpc.vpc_id` →
/// ("vpc", "vpc_id"). Returns `None` if no binding matches a prefix.
fn resolve_resource_address<'a>(
    state: &'a StateFile,
    query: &'a str,
) -> Option<(&'a ResourceState, Option<&'a str>)> {
    // Walk all resources, keep the one whose binding (or fallback
    // name) matches the longest prefix of `query`. Equal-length
    // candidates: binding wins over name (matches the historical
    // `find_resource_by_query` precedence).
    let mut best: Option<(&'a ResourceState, &'a str, bool)> = None;
    for rs in state.resources() {
        for (candidate, is_binding) in candidate_addresses(rs) {
            if query_starts_with_address(query, candidate) {
                let take = match &best {
                    None => true,
                    Some((_, prev, prev_is_binding)) => {
                        candidate.len() > prev.len()
                            || (candidate.len() == prev.len() && is_binding && !*prev_is_binding)
                    }
                };
                if take {
                    best = Some((rs, candidate, is_binding));
                }
            }
        }
    }

    let (rs, matched, _) = best?;
    let attribute = if query.len() == matched.len() {
        None
    } else {
        // matched is a strict prefix; the byte after it must be '.'
        // (guaranteed by query_starts_with_address).
        Some(&query[matched.len() + 1..])
    };
    Some((rs, attribute))
}

fn format_state_lookup_json(
    state: &StateFile,
    row: &ResourceState,
    attribute: Option<&str>,
) -> Result<String, AppError> {
    let resource = StateShowResource::from_row(row)
        .map_err(|error| AppError::Config(format!("Failed to render state JSON: {error}")))?;

    let value = match attribute {
        None => serde_json::to_value(&resource)
            .expect("the public state resource type must always serialize"),
        Some(attribute) if resource.current.kind == StateShowCurrentKind::CreateInFlight => {
            let current = current_for_state_command(state, row);
            let StateCommandCurrent::CreateInFlight(pending) = StateCommandCurrent::from(&current)
            else {
                unreachable!("public and internal current kinds must agree")
            };
            let display_name = row
                .binding
                .as_ref()
                .map(|binding| binding.as_str())
                .unwrap_or(row.identity.as_str());
            return Err(AppError::Config(format!(
                "Cannot look up attribute '{attribute}' on resource '{display_name}': {}.",
                create_in_flight_status(pending)
            )));
        }
        Some(attribute) => resource
            .current
            .attributes
            .get(attribute)
            .cloned()
            .ok_or_else(|| {
                let display_name = row
                    .binding
                    .as_ref()
                    .map(|binding| binding.as_str())
                    .unwrap_or(row.identity.as_str());
                AppError::Config(format!(
                    "Attribute '{attribute}' not found on resource '{display_name}'."
                ))
            })?,
    };

    serde_json::to_string_pretty(&value)
        .map_err(|error| AppError::Config(format!("Failed to serialize state JSON: {error}")))
}

/// Candidate addresses for a resource, paired with `is_binding` so the
/// longest-prefix tie-break can prefer bindings over identities.
fn candidate_addresses(rs: &ResourceState) -> impl Iterator<Item = (&str, bool)> {
    rs.binding
        .as_ref()
        .map(|binding| (binding.as_str(), true))
        .into_iter()
        .chain(std::iter::once((rs.identity.as_str(), false)))
}

/// `true` if `query` is exactly `address` or starts with `address` + '.'.
/// Bare substring `starts_with` would mis-match `r.distribution_v2`
/// against binding `r.distribution`.
fn query_starts_with_address(query: &str, address: &str) -> bool {
    if query == address {
        return true;
    }
    let rest = match query.strip_prefix(address) {
        Some(r) => r,
        None => return false,
    };
    rest.starts_with('.')
}

/// Render a resource attribute (or the full sorted attribute map when
/// `attribute` is `None`) in the same shape `format_state_lookup`
/// historically produced.
fn format_resource_value(
    rs: &ResourceState,
    current: &Current,
    attribute: Option<&str>,
    json_output: bool,
) -> Result<String, AppError> {
    match StateCommandCurrent::from(current) {
        StateCommandCurrent::State {
            state: _state,
            kind: _kind,
        } => match attribute {
            Some(attr) => format_resource_attribute_value(rs, attr, json_output),
            None if !rs.deposed.is_empty() => format_resource_full_value_with_deposed(rs),
            None => Ok(rs.format_attributes_for_state_show()),
        },
        StateCommandCurrent::CreateInFlight(pending) => match attribute {
            Some(attr) => {
                let display_name = rs
                    .binding
                    .as_ref()
                    .map(|binding| binding.as_str())
                    .unwrap_or(rs.identity.as_str());
                Err(AppError::Config(format!(
                    "Cannot look up attribute '{attr}' on resource '{display_name}': {}.",
                    create_in_flight_status(pending)
                )))
            }
            None => {
                let status = create_in_flight_status(pending);
                if json_output {
                    Ok(serde_json::to_string_pretty(&status)
                        .expect("in-flight status is serializable"))
                } else {
                    Ok(status)
                }
            }
        },
        StateCommandCurrent::CreateOutcomeUnknown(unknown) => match attribute {
            Some(attr) => {
                let display_name = rs
                    .binding
                    .as_ref()
                    .map(|binding| binding.as_str())
                    .unwrap_or(rs.identity.as_str());
                Err(AppError::Config(format!(
                    "Cannot look up attribute '{attr}' on resource '{display_name}': {}.",
                    create_outcome_unknown_status(unknown)
                )))
            }
            None => {
                let status = create_outcome_unknown_status(unknown);
                if json_output {
                    Ok(serde_json::to_string_pretty(&status)
                        .expect("outcome-unknown status is serializable"))
                } else {
                    Ok(status)
                }
            }
        },
    }
}

fn format_resource_attribute_value(
    rs: &ResourceState,
    attr: &str,
    json_output: bool,
) -> Result<String, AppError> {
    let Some(value) = rs.format_attribute_for_state_show(attr, json_output) else {
        return missing_attribute_error(rs, attr);
    };
    Ok(value)
}

fn format_resource_full_value_with_deposed(rs: &ResourceState) -> Result<String, AppError> {
    Ok(rs.format_generations_for_state_show())
}

fn missing_attribute_error<T>(rs: &ResourceState, attr: &str) -> Result<T, AppError> {
    let display_name = rs
        .binding
        .as_ref()
        .map(|binding| binding.as_str())
        .unwrap_or(rs.identity.as_str());
    Err(AppError::Config(format!(
        "Attribute '{}' not found on resource '{}'.",
        attr, display_name
    )))
}

/// Run state lookup command
async fn run_state_lookup(
    runtime: &crate::runtime::CommandRuntime,
    query: &str,
    path: Option<&Path>,
    state_url: Option<&str>,
    json_output: bool,
    provider_context: &ProviderContext,
) -> Result<(), AppError> {
    let state =
        require_state_file(load_state_file(runtime, path, state_url, provider_context).await?)?;
    let output = format_state_lookup(&state, query, json_output)?;
    println!("{}", output);
    Ok(())
}

/// Build a synthetic `Plan` from a state file for TUI display.
///
/// Each resource in the state becomes a `Read` effect so the TUI can
/// render it with all attributes in the detail panel.
fn build_plan_from_state(state: &StateFile) -> carina_core::plan::SnapshotPlan {
    let mut plan = carina_core::plan::SnapshotPlan::default();
    for rs in state.resources() {
        let id = ResolvedResourceId::with_provider_identity(
            &rs.provider,
            &rs.resource_type,
            rs.identity.clone(),
            rs.directives.provider_instance.clone(),
        );
        let attributes = rs
            .persisted_attributes()
            .map(PersistedAttributes::to_values)
            .unwrap_or_default()
            .into_iter()
            .collect();

        plan.add(Effect::Read {
            resource: ResolvedDataSource::from_persisted_parts(
                id,
                attributes,
                rs.directives.clone().into(),
                rs.binding.clone(),
                rs.dependency_bindings.clone(),
                rs.directives.depends_on.clone(),
            ),
        });
    }
    plan
}

/// Format state show output (non-TUI mode).
///
/// Shows all resources with their type, identity/binding, and full attributes.
fn format_state_show(state: &StateFile) -> String {
    let mut output = String::new();
    for (i, rs) in state.resources().iter().enumerate() {
        if i > 0 {
            output.push('\n');
        }
        let display_name = rs
            .binding
            .as_ref()
            .map(|binding| binding.as_str())
            .unwrap_or(rs.identity.as_str());
        output.push_str(&format!(
            "# {}.{} ({})\n",
            rs.provider, rs.resource_type, display_name
        ));

        let current = current_for_state_command(state, rs);
        match StateCommandCurrent::from(&current) {
            StateCommandCurrent::State {
                state: _state,
                kind: _kind,
            } => format_attributes_for_show(
                &mut output,
                rs.persisted_attributes()
                    .unwrap_or(&PersistedAttributes::default()),
                "  ",
            ),
            StateCommandCurrent::CreateInFlight(pending) => {
                output.push_str(&format!("  {}\n", create_in_flight_status(pending)));
            }
            StateCommandCurrent::CreateOutcomeUnknown(unknown) => {
                output.push_str(&format!("  {}\n", create_outcome_unknown_status(unknown)));
            }
        }
        for deposed in &rs.deposed {
            output.push_str(&format!(
                "  {}\n",
                deposed_state_marker(&deposed.key, &deposed.identifier)
            ));
            format_attributes_for_show(&mut output, deposed.persisted_attributes(), "    ");
        }
    }
    output
}

fn format_attributes_for_show(output: &mut String, attributes: &PersistedAttributes, indent: &str) {
    let mut keys: Vec<&String> = attributes.keys().collect();
    keys.sort();
    for key in keys {
        output.push_str(&format!(
            "{}{} = {}\n",
            indent,
            RenderedKey::from_raw(key),
            attributes
                .rendered_attribute(key)
                .expect("key belongs to loaded attributes")
        ));
    }
}

/// Run state show command
async fn run_state_show(
    runtime: &crate::runtime::CommandRuntime,
    path: Option<&Path>,
    state_url: Option<&str>,
    tui: bool,
    json: bool,
    provider_context: &ProviderContext,
) -> Result<(), AppError> {
    let state = load_state_file(runtime, path, state_url, provider_context).await?;

    let Some(state) = state else {
        if json {
            let document = StateShowDocument::absent();
            let json = serde_json::to_string_pretty(&document)
                .map_err(|error| format!("Failed to serialize state JSON: {error}"))?;
            println!("{json}");
            return Ok(());
        }
        return Err(AppError::Config("No state file found.".to_string()));
    };

    if json {
        let document = StateShowDocument::from_state(&state)
            .map_err(|error| format!("Failed to render state JSON: {error}"))?;
        let json_str = serde_json::to_string_pretty(&document)
            .map_err(|error| format!("Failed to serialize state JSON: {error}"))?;
        println!("{}", json_str);
        return Ok(());
    }

    if state.resources().is_empty() {
        println!("No resources in state.");
        return Ok(());
    }

    if tui {
        let plan =
            build_plan_from_state(&state).admit(&carina_core::schema::SchemaRegistry::new())?;
        carina_tui::run_inventory(carina_core::detail_rows::StateInventoryDisplay::new(&plan)?)?;
    } else {
        let output = format_state_show(&state);
        print!("{}", output);
    }

    Ok(())
}

/// Run state bucket delete command
async fn run_state_bucket_delete(
    runtime: &crate::runtime::CommandRuntime,
    bucket_name: &str,
    force: bool,
    path: &Path,
    provider_context: &ProviderContext,
) -> Result<(), AppError> {
    let project = carina_core::paths::ResolvedPath::new(path)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let base_dir = &project;
    let color_mode = runtime.color_mode();
    let (providers, loaded) = ProviderLoad::load_configuration(
        runtime,
        base_dir,
        provider_context,
        &mut crate::commands::human_provider_notices(runtime.color_mode()),
    )?;
    let duplicate_declarations = loaded.duplicate_declarations;
    let parsed = loaded.parsed;

    let backend_config = parsed
        .backend
        .as_ref()
        .ok_or("No backend configuration found.")?;
    let state_config = StateBackendConfig::try_from(backend_config)
        .map_err(carina_state::BackendError::from)
        .map_err(AppError::Backend)?;
    let settings = state_config
        .as_s3()
        .ok_or("The configured backend does not manage an S3 bucket")?;
    // Bucket deletion intentionally targets the configured NEW backend during
    // pending migration. This typed selection proves that the requested name
    // is that configured bucket; delete an orphaned OLD bucket out of band.
    let selection = BackendSelection::for_bucket_delete(settings, bucket_name)
        .map_err(|error| AppError::Config(error.into_message()))?;

    // Provider loading depends only on the authored source/version. Validate
    // that command wiring before asking the operator to confirm deletion; the
    // resolved provider values needed for construction can wait until after
    // confirmation.

    let validated_config =
        providers.validate_read_only_config(parsed, base_dir, &duplicate_declarations)?;

    println!(
        "{}",
        "WARNING: This will delete the state bucket and every object and object version in it, including all state history."
            .red(color_mode)
            .bold(color_mode)
    );
    println!("Bucket: {}", bucket_name.yellow(color_mode));

    if !force {
        println!();
        println!(
            "{}",
            "Type the bucket name to confirm deletion:".yellow(color_mode)
        );
        print!("  Enter bucket name: ");
        std::io::Write::flush(&mut std::io::stdout()).map_err(|e| e.to_string())?;

        let mut input = String::new();
        std::io::stdin()
            .read_line(&mut input)
            .map_err(|e| e.to_string())?;

        if input.trim() != bucket_name {
            println!();
            println!("{}", "Deletion cancelled.".yellow(color_mode));
            return Ok(());
        }
    }

    let provider_name = selection.provider_name();
    let resource_type = selection.resource_type();
    let provider_inputs = load_state_bucket_delete_provider_inputs(
        runtime,
        validated_config.resources(),
        base_dir,
        &validated_config
            .context()
            .provider_context()
            .with_runtime(provider_context),
        validated_config.context().schemas(),
        validated_config.context().credential_catalog(),
    )
    .await?;
    let bucket_provider = create_state_bucket_delete_provider(
        &validated_config,
        provider_inputs.configs(),
        provider_name,
        validated_config.provider_plan(),
    )
    .await?;

    // The delete requests force_delete, so the provider empties the bucket
    // (all objects and versions) before deleting it.
    println!();
    println!("{}", "Emptying bucket...".cyan(color_mode));

    // Delete the bucket resource (identifier is the bucket name)
    // Backend bucket is provider-default; named-instance routing is
    // a DSL concern that doesn't apply to the implicit state bucket.
    let schemas = validated_config.context().schemas();
    let permit = state_bucket_delete_permit(
        schemas,
        validated_config.resources(),
        provider_name,
        resource_type,
    )?;
    match carina_core::executor::dispatch_delete(bucket_provider.provider(), permit, schemas).await
    {
        Ok(()) => {
            println!(
                "{}",
                format!("Deleted state bucket: {}", bucket_name)
                    .green(color_mode)
                    .bold(color_mode)
            );
            Ok(())
        }
        Err(e) => Err(AppError::Provider(e)),
    }
}

fn state_bucket_delete_permit(
    schemas: &carina_core::schema::SchemaRegistry,
    configuration: &carina_core::parser::ExpandedInferredFile,
    provider: &str,
    resource_type: &str,
) -> Result<carina_core::executor::DeletePermit, AppError> {
    let admitted =
        carina_core::resolved_graph::ResolvedInitialDeletePlan::from_backend_configuration(
            configuration,
            provider,
            resource_type,
            schemas,
        )
        .map_err(|error| state_bucket_delete_error(configuration, error))?
        .admit(schemas)?;
    carina_core::executor::prepare_initial_delete(&admitted).ok_or_else(|| {
        AppError::Config("State bucket delete is not ready for scheduler dispatch".to_owned())
    })
}

fn state_bucket_delete_error(
    configuration: &carina_core::parser::ExpandedInferredFile,
    error: carina_core::resolved_graph::ExpandedGraphResolutionError,
) -> AppError {
    use carina_core::resolved_graph::{BackendResourceError, ExpandedGraphResolutionError};
    use carina_core::resource::{ConcreteValue, Value};
    // Diagnostics read the same configured bucket that core selected for the
    // permit. No separate command argument can replace its target or name.
    let bucket_name = || {
        configuration
            .backend
            .as_ref()
            .and_then(|backend| backend.attributes.get("bucket"))
            .and_then(|value| match value.as_value() {
                Value::Concrete(ConcreteValue::String(name)) => {
                    Some(name.expose_plaintext().to_owned())
                }
                _ => None,
            })
            .unwrap_or_default()
    };
    match error {
        ExpandedGraphResolutionError::BackendResource(BackendResourceError::Identity(error)) => {
            AppError::InvalidStateBucketIdentity {
                bucket_name: bucket_name(),
                error,
            }
        }
        ExpandedGraphResolutionError::BackendResource(BackendResourceError::Identifier(error)) => {
            AppError::InvalidStateBucketProviderIdentifier {
                bucket_name: bucket_name(),
                error,
            }
        }
        error => error.into(),
    }
}

async fn load_state_bucket_delete_provider_inputs<E>(
    runtime: &crate::runtime::CommandRuntime,
    parsed: &carina_core::parser::ExpandedFile<E>,
    base_dir: &carina_core::paths::ResolvedPath,
    provider_context: &ProviderContext,
    schemas: &carina_core::schema::SchemaRegistry,
    credential_catalog: &crate::wiring::RuntimeCredentialCatalog,
) -> Result<ReadOnlyProviderInputs, AppError> {
    load_and_resolve_read_only_provider_configs(
        runtime,
        parsed,
        base_dir,
        provider_context,
        schemas,
        credential_catalog,
    )
    .await
}

async fn create_state_bucket_delete_provider<R>(
    validated_config: &ValidatedConfig<R>,
    provider_configs: &carina_core::parser::ReadOnlyProviderConfigs,
    provider_name: &str,
    plan: &provider_mod::ProviderPlan,
) -> Result<carina_core::provider::InitializedProvider, AppError> {
    let ctx = validated_config.context();
    let factory = provider_mod::find_factory(ctx.factories(), provider_name)
        .ok_or_else(|| format!("No provider factory found for '{provider_name}'"))?;
    let construction =
        prepare_default_provider_construction(factory, provider_name, provider_configs, plan)?;
    provider_mod::ProviderBoundary::initialize(&construction)
        .await
        .map_err(AppError::Provider)
}

/// Run state refresh command
pub async fn run_state_refresh(
    runtime: &crate::runtime::CommandRuntime,
    path: &Path,
    lock: bool,
    provider_context: &ProviderContext,
    cancel: ShutdownToken,
) -> Result<(), AppError> {
    let project = carina_core::paths::ResolvedPath::new(path)
        .map_err(|error| AppError::Config(error.to_string()))?;
    let base_dir = &project;
    let color_mode = runtime.color_mode();
    let (providers, loaded) = ProviderLoad::load_configuration(
        runtime,
        base_dir,
        provider_context,
        &mut crate::commands::human_provider_notices(runtime.color_mode()),
    )?;
    let duplicate_declarations = loaded.duplicate_declarations;
    let parsed = loaded.parsed;
    let unresolved = loaded.unresolved_parsed;

    super::apply::symlink_retarget_test_barrier("CARINA_TEST_STATE_REFRESH_CONFIG_HANDSHAKE_DIR")
        .await;

    let validated_config = providers.validate_state_refresh_config(
        parsed,
        unresolved,
        base_dir,
        &duplicate_declarations,
    )?;

    let verified_backend = verify_for_mutation(
        base_dir,
        path,
        validated_config.resources().backend.as_ref(),
        DriftCommand::RefreshState,
    )?;

    // Create backend
    let backend = verified_backend
        .resolve(&cancel)
        .await
        .map_err(AppError::Backend)?;

    let section = cancel.enter_cleanup_section()?;

    // Acquire lock (unless --lock=false)
    let state_lock = if lock {
        println!("{}", "Acquiring state lock...".cyan(color_mode));
        let li = backend
            .acquire_lock("refresh", section)
            .await
            .map_err(|error| map_lock_error(error, path))?;
        println!("  {} Lock acquired", "✓".green(color_mode));
        StateLock::Held(li)
    } else {
        println!(
            "{}",
            "Warning: State locking is disabled. This is unsafe if others might run commands against the same state."
                .yellow(color_mode)
                .bold(color_mode)
        );
        StateLock::disabled_by_cli_flag(section)
    };

    let op_result = run_state_refresh_locked(
        validated_config,
        backend.as_ref(),
        state_lock.as_ref(),
        base_dir,
        provider_context,
        cancel.clone(),
    )
    .await;

    let release_result = release_lock_after_execute(
        FinalizationContext::new(&backend, path),
        state_lock.as_ref(),
    )
    .await;
    if state_lock.is_held()
        && release_result.is_ok()
        && matches!(op_result, Err(AppError::Interrupted))
    {
        println!("  {} Lock released", "✓".green(color_mode));
    }
    op_result?;
    release_result
}

/// State available to exports only after the read-only refresh path completes.
pub(super) struct RefreshedState<'a> {
    state: &'a StateFile,
}

pub(crate) async fn run_state_refresh_locked(
    validated_config: impl Into<crate::wiring::ValidatedStateRefresh>,
    backend: &dyn StateBackend,
    lock: StateLockRef<'_>,
    base_dir: &carina_core::paths::ResolvedPath,
    provider_context: &ProviderContext,
    cancel: ShutdownToken,
) -> Result<(), AppError> {
    let (mut validated_config, desired_source) = validated_config.into().into_parts();
    let color_mode = validated_config.context().runtime().color_mode();
    let (file, authority) = carina_state::ObservationStateAuthority::load(backend).await?;
    let mut state_file = authority.bind(file);
    crate::commands::apply::prune_legacy_data_source_rows_persist_if_changed(
        backend,
        lock,
        &mut state_file,
        &validated_config.resources().data_sources,
    )
    .await?;

    if state_file.as_ref().is_none_or(|s| s.resources().is_empty()) {
        let msg = if state_file.is_none() {
            "No state file found. Nothing to refresh."
        } else {
            "No resources in state. Nothing to refresh."
        };
        println!("{}", msg.yellow(color_mode));
        return Ok(());
    }

    let state_blocks = validated_config.reconcile_for_state_refresh(&state_file);
    let (ctx, parsed) = validated_config.context_and_resources();

    let provider_inputs = load_and_resolve_refresh_provider_configs(
        validated_config.context().runtime(),
        parsed,
        base_dir,
        &ctx.provider_context().with_runtime(provider_context),
        ctx.schemas(),
        ctx.credential_catalog(),
    )
    .await?;

    let expansion_prelude = crate::wiring::DeferredForExpansionPrelude::new_for_state_refresh(
        parsed,
        &state_blocks.targets.removed_from,
        &state_file,
        ctx.schemas(),
    )?;
    let prepared_rows = expansion_prelude.prepared_rows().clone();
    let sorted_resources = expansion_prelude.sorted_resources();

    // Select provider
    let provider = get_read_only_provider_with_ctx(
        ctx,
        provider_inputs.configs(),
        ProgressSink::Human,
        validated_config.provider_plan(),
    )
    .await?;

    println!();
    let progress = ProgressBackend::new(color_mode, ProgressSink::Human);
    let refresh_phase = RefreshPhase::start(&progress);

    // Read states for all resources using identifier from state.
    // Cancel stops dispatching new reads, then waits for in-flight reads to finish
    // so provider futures are not dropped mid-call.
    let mut managed_current = HashMap::new();
    let mut managed_reads = Vec::new();
    let mut missing_provider_identifier_ids = HashSet::new();
    for resource in sorted_resources {
        let Some(loaded) = prepared_rows.refreshable.current(&resource.id) else {
            continue;
        };
        let target = loaded.read_target();
        match loaded.into_current() {
            Current::Present(_present) => {
                managed_reads.push(target.expect("present refreshable current has a read target"));
            }
            Current::MissingIdentifier(state) => {
                warn_missing_provider_identifier(color_mode, &resource.id);
                missing_provider_identifier_ids.insert(resource.id.clone());
                managed_current.insert(resource.id.clone(), Current::MissingIdentifier(state));
            }
            Current::CreateInFlight(pending) => {
                managed_current.insert(resource.id.clone(), Current::CreateInFlight(pending));
            }
            Current::CreateOutcomeUnknown(unknown) => {
                managed_current.insert(resource.id.clone(), Current::CreateOutcomeUnknown(unknown));
            }
            Current::Absent(_state) => {}
        }
    }
    let (managed_states, mut already_refreshed) = refresh_existing_resources_until_cancelled(
        #[cfg(test)]
        ctx.runtime(),
        &provider,
        managed_reads,
        &cancel,
    )
    .await?;
    managed_current.extend(managed_states);
    match cancel.phase() {
        ShutdownPhase::Running => {}
        ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            return Err(AppError::Interrupted);
        }
    }

    // Build and refresh typed orphans before expansion. A persisted loop
    // child is still classified as an orphan at this point; expansion keeps
    // that ownership intact and the shared prior-state view supplies it to
    // every hydration/lift stage.
    let pre_expansion_desired_ids: HashSet<ResourceId> =
        sorted_resources.iter().map(|r| r.id.clone()).collect();
    let loaded_orphans = prepared_rows
        .refreshable
        .build_orphans(&pre_expansion_desired_ids);
    let (refreshed_orphans, refreshed_orphan_ids) = refresh_orphans_until_cancelled(
        #[cfg(test)]
        ctx.runtime(),
        &provider,
        loaded_orphans,
        state_file.as_ref(),
        ctx.schemas(),
        &cancel,
    )
    .await?;
    for (id, loaded) in refreshed_orphans.iter() {
        match loaded.current() {
            Current::Absent(_state) => {}
            Current::Present(_present) => {}
            Current::CreateInFlight(_pending) => {}
            Current::CreateOutcomeUnknown(_unknown) => {}
            Current::MissingIdentifier(_state) => {
                warn_missing_provider_identifier(color_mode, id);
                missing_provider_identifier_ids.insert(id.clone());
            }
        }
    }
    let mut orphans = refreshed_orphans.into_plan_orphans();
    already_refreshed.extend(refreshed_orphan_ids);

    // carina#3272: expand `for _, _ in <iter> { ... }` loops the same
    // way `run_apply_locked` does, so the materialised children land
    // in `sorted_resources` (and therefore in the orphan-classification
    // `desired_ids` set below + the `lift_prior_state_enum_leaves`
    // input slice). Without this, every for-loop-produced resource is
    // mis-classified as `(orphan)` on refresh and its enum-typed attrs
    // skip the Enum lift, surfacing snake_case ↔ SCREAMING_CASE
    // as a phantom `~` diff.
    //
    // Unlike plan/apply, refresh uses the prelude's address-preserving typed
    // transition: pending moves and renames remain unapplied. The
    // `already_refreshed` set still prevents redundant child reads.
    // carina#3278: route the expand → child-refresh → hydrate(2nd) →
    // lift quartet through the shared constructor so this path and
    // `run_apply_locked` cannot drift on the sequence again.
    // carina#3739: `build_saved_attrs` returns raw persisted values; consuming
    // them through `lift` is required before the typed expansion input accepts
    // the map for Phase 2.5 hydration.
    crate::wiring::hydrate_prior_managed_states(
        &mut managed_current,
        &mut orphans,
        &provider,
        expansion_prelude.saved_attrs(),
        state_file.as_ref(),
    )
    .await?;
    let saved_dep_bindings: HashMap<
        ResourceId,
        carina_core::resource::PersistedDestroyDependencies,
    > = state_file
        .as_ref()
        .map(|sf| {
            sorted_resources
                .iter()
                .filter_map(|r| {
                    let identity = r.id.identity_str()?;
                    let rs = sf.find_resource(&r.id.provider, &r.id.resource_type, identity)?;
                    if rs.dependency_bindings.is_empty() {
                        None
                    } else {
                        Some((r.id.clone(), rs.dependency_bindings.clone()))
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    let addressed_expansion =
        expansion_prelude.preserve_addresses(crate::wiring::PreserveDeferredForExpansionInputs {
            managed_current,
            orphans,
            already_refreshed,
        });
    let data_source_values = addressed_expansion
        .read_data_sources_phase2(AddressedDataSourceReadInputs {
            graph_metadata: carina_core::resolved_graph::DataSourceReadGraphMetadata::from_expanded(
                parsed,
            ),
            provider_context: ctx.provider_context(),
            provider: &provider,
            refresh_phase: Some(&refresh_phase),
            compositions: &parsed.compositions,
            data_sources: &parsed.data_sources,
            remote_bindings: provider_inputs.remote_bindings(),
            schemas: ctx.schemas(),
            saved_dep_bindings: &saved_dep_bindings,
            cancel: Some(&cancel),
        })
        .await?
        .into_values()?;
    match cancel.phase() {
        ShutdownPhase::Running => {}
        ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            return Err(AppError::Interrupted);
        }
    }
    let mut prepared_expansion = addressed_expansion.seal(data_source_values);
    let sorted_resources = validated_config
        .expand_refresh_and_lift_states(crate::wiring::ValidatedExpandRefreshAndLiftInputs {
            provider: &provider,
            comparison_provider: &provider,
            expansion: &mut prepared_expansion,
            warning_policy: crate::wiring::DeferredForWarningPolicy::Print,
            remote_bindings: provider_inputs.remote_bindings(),
            state_file: &state_file,
            saved_dep_bindings: &saved_dep_bindings,
            refresh_phase: &refresh_phase,
        })
        .await?;
    let (ctx, parsed) = validated_config.context_and_resources();
    let crate::wiring::PreparedDeferredForExpansionParts {
        addressed,
        mut data_source_values,
        wait_aliases,
    } = prepared_expansion.into_parts();
    let projected_state = addressed.projected_state(state_file.as_ref());
    let crate::wiring::AddressedStateParts {
        mut managed_current,
        orphans,
        saved_attrs: saved_attrs_for_expansion,
        ..
    } = addressed.into_parts();
    data_source_values = crate::wiring::read_expanded_data_sources_phase2(
        data_source_values,
        crate::wiring::ExpandedDataSourceReadInputs {
            graph_metadata: carina_core::resolved_graph::DataSourceReadGraphMetadata::from_expanded(
                parsed,
            ),
            provider_context: ctx.provider_context(),
            provider: &provider,
            refresh_phase: Some(&refresh_phase),
            managed: &sorted_resources,
            compositions: &parsed.compositions,
            data_sources: &parsed.data_sources,
            managed_current: &managed_current,
            orphans: &orphans,
            remote_bindings: provider_inputs.remote_bindings(),
            schemas: ctx.schemas(),
            wait_aliases: &wait_aliases,
            saved_dep_bindings: &saved_dep_bindings,
            cancel: Some(&cancel),
        },
    )
    .await?
    .into_values()?;
    for (resource, value) in data_source_values.iter() {
        if let DataSourceValue::DeferredToApply(unresolved) = value {
            eprintln!(
                "{}",
                format_deferred_state_refresh_warning(resource, unresolved).yellow(color_mode)
            );
        }
    }
    match cancel.phase() {
        ShutdownPhase::Running => {}
        ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            return Err(AppError::Interrupted);
        }
    }

    // Expansion can make a pre-expansion orphan desired. Keep orphan metadata
    // typed until this non-planning command needs one unified writeback view.
    let desired_ids: HashSet<ResourceId> = sorted_resources.iter().map(|r| r.id.clone()).collect();
    let orphan_ids: Vec<ResolvedResourceId> = orphans
        .keys()
        .filter(|id| !desired_ids.contains(*id))
        .cloned()
        .map(ResolvedResourceId::new)
        .collect();
    let desired_orphans = orphans.clone();
    managed_current = into_all_prior_states(orphans, managed_current);

    // Restore managed attributes from the same lifted map used by the
    // expansion hydration above (CloudControl doesn't always return them).
    // Data sources have no persisted rows and therefore hydrate against an
    // empty saved-attribute set even when a managed orphan shares their ID.
    let saved_attrs = saved_attrs_for_expansion;
    crate::wiring::hydrate_prior_data_source_values(
        &mut managed_current,
        &mut data_source_values,
        &mut Orphans::new(),
        &provider,
        &saved_attrs,
        &projected_state,
    )
    .await?;
    crate::wiring::lift_data_source_value_enum_leaves(
        &mut data_source_values,
        &parsed.data_sources,
        ctx.schemas(),
    );
    // awscc#251: also lift the provider-read managed current states (not just
    // `saved_attrs`) — the values read at the refresh loop above arrive
    // as plain `String` for IAM enum fields and must be lifted before
    // they are written back / compared.
    // carina#3272: same `sorted_resources` reason as above.
    lift_prior_state_enum_leaves(
        &mut managed_current,
        &mut Orphans::new(),
        &sorted_resources,
        ctx.schemas(),
    );

    // Reject invalid move declarations; only the shadow desired pipeline reconciles addresses.
    crate::wiring::resolve_moved_pairs(
        ctx,
        parsed,
        &sorted_resources,
        &parsed.data_sources,
        &state_file,
    )?;
    let validated_config = validated_config.resolve_graph(state_file.as_ref())?;
    let (ctx, expanded_graph) = validated_config.context_and_resources();
    let parsed = expanded_graph.configuration();
    let resolved_resources = sorted_resources
        .iter()
        .cloned()
        .map(|resource| expanded_graph.resolve_resource(resource, ctx.schemas()))
        .collect::<Result<Vec<_>, _>>()?;

    // Read-only refresh can proceed even when full desired preparation is
    // unavailable (for example default_tags needs an unread upstream). Such
    // a failure grants no release authority and never changes the read route.
    let final_desired = match desired_source {
        Some(source) => {
            let inputs = crate::wiring::RefreshedDesiredInputs {
                context: ctx,
                source,
                provider: &provider,
                state_file: &state_file,
                current: &managed_current,
                orphans: &desired_orphans,
                data_source_values: &data_source_values,
                remote_bindings: provider_inputs.remote_bindings(),
                preread: provider_inputs.preread(),
                refresh_phase: &refresh_phase,
                saved_dependencies: &saved_dep_bindings,
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AppError::Interrupted),
                result = crate::wiring::prepare_refreshed_desired(inputs) => match result {
                    Ok(desired) => Some(desired),
                    Err(_) => {
                        // Provider/type errors may carry values. Record only this
                        // fixed classification; refresh remains fail-closed.
                        log::debug!("State refresh desired preparation unavailable; retaining previous secret hashes");
                        None
                    }
                }
            }
        }
        None => None,
    };

    let mut state = state_file.take().unwrap();

    drop(refresh_phase);

    let mut refresh_counts = StateRefreshCounts::default();

    for resource in &resolved_resources {
        if missing_provider_identifier_ids.contains(&resource.id) {
            continue;
        }
        let fresh_current = match managed_current.get(&resource.id) {
            Some(current) => current,
            None => continue, // Not in state, skip
        };
        diff_display_update_resource_with_provider(
            color_mode,
            &resource.resolved_id(),
            fresh_current,
            &mut state,
            Some(resource),
            final_desired.as_ref(),
            ctx.schemas(),
            &provider,
            "",
            &mut refresh_counts,
        )?;
    }

    // Process orphaned resources (in state but removed from config)
    for orphan_id in &orphan_ids {
        if missing_provider_identifier_ids.contains(orphan_id.as_inner()) {
            continue;
        }
        let fresh_current = match managed_current.get(orphan_id.as_inner()) {
            Some(current) => current,
            None => continue,
        };
        diff_display_update_resource_with_provider(
            color_mode,
            orphan_id,
            fresh_current,
            &mut state,
            None,
            None,
            ctx.schemas(),
            &provider,
            " (orphan)",
            &mut refresh_counts,
        )?;
    }

    let deposed_summary = refresh_deposed_generations_until_cancelled(
        color_mode,
        &provider,
        &prepared_rows.refreshable,
        &mut state,
        &resolved_resources,
        ctx.schemas(),
        &cancel,
    )
    .await?;
    match cancel.phase() {
        ShutdownPhase::Running => {}
        ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
            return Err(AppError::Interrupted);
        }
    }

    prepared_rows.removed.apply_to(&mut state);

    // Re-resolve exports using refreshed state
    let skipped_exports = if !parsed.export_params.is_empty() {
        let refreshed_state = RefreshedState { state: &state };
        let wait_aliases: Vec<carina_core::binding_index::WaitAliasSpec> = parsed
            .wait_bindings
            .iter()
            .map(carina_core::binding_index::WaitAliasSpec::from)
            .collect();
        // State refresh path: no head-of-pipeline resolver pass has run,
        // so `parsed.compositions` still carry the authored
        // `ResourceRef` snapshots that post-apply export resolution
        // re-resolution needs (#3169 / #3177).
        let post_apply_states =
            crate::commands::shared::state_writeback::PostApplyStates::without_mutations(
                NoProviderWrites::from_state_refresh(&refreshed_state),
                &sorted_resources
                    .iter()
                    .cloned()
                    .map(carina_core::resource::Resource::into_value_snapshot)
                    .collect::<Vec<_>>(),
                &managed_current,
                &data_source_values,
                refreshed_state.state,
            );
        let plan_input_current = carina_core::resource::into_plan_input_current_map(
            managed_current.clone(),
            ctx.schemas(),
            &sorted_resources,
        );
        let export_bindings = crate::wiring::post_observation_live_bindings(
            &sorted_resources,
            &parsed.compositions,
            &plan_input_current,
            &data_source_values,
            provider_inputs.remote_bindings(),
            &wait_aliases,
        );

        let checked_exports = crate::wiring::settle_type_checks(
            carina_core::validation::deferred_types::TypeCheckSession::run(
                ctx.provider_context(),
                |session| {
                    carina_core::validation::check_export_values_pre_apply(
                        &parsed.export_params,
                        &export_bindings,
                        session,
                        carina_core::parser::retained::ProjectedPhase::apply_context(
                            &carina_core::resource::knowledge::KnowledgeContext::apply(
                                &export_bindings,
                            ),
                        ),
                    )
                    .map_err(AppError::Validation)
                },
            ),
            AppError::Validation,
        )?;
        let values = crate::commands::shared::state_writeback::resolve_export_values_post_apply(
            crate::commands::shared::state_writeback::ResolveExportValuesPostApplyInput {
                export_params: &checked_exports,
                pre_resolve_compositions: &parsed.compositions,
                post_apply_states: &post_apply_states,
                remote_bindings: provider_inputs.remote_bindings(),
                schemas: ctx.schemas(),
                wait_aliases: &wait_aliases,
                provider_context: ctx.provider_context(),
            },
        )?;
        let resolution = crate::commands::shared::state_writeback::materialize_exports(&values)?;
        resolution.write_into(color_mode, &mut state)
    } else {
        SkippedExports::default()
    };

    // Save state (with or without lock validation)
    match lock.mode() {
        StateLockMode::Held(lock) => {
            crate::commands::apply::save_state_locked(backend, lock, &mut state).await?
        }
        StateLockMode::Disabled(disabled) => {
            crate::commands::apply::save_state_unlocked(backend, disabled, &mut state).await?
        }
    }

    // Summary
    println!(
        "{}",
        format_state_refresh_summary(
            refresh_counts.updated,
            refresh_counts.unchanged,
            &deposed_summary,
        )
    );
    println!(
        "  {} State saved (serial: {})",
        "✓".green(color_mode),
        state.serial
    );

    if !skipped_exports.is_empty() {
        println!(
            "  {} {}",
            "!".yellow(color_mode),
            skipped_exports.count_description()
        );
        return Err(AppError::Config(skipped_exports.failure_message()));
    }

    Ok(())
}

fn format_state_refresh_summary(
    updated_count: u32,
    unchanged_count: u32,
    deposed_summary: &DeposedRefreshSummary,
) -> String {
    let base = format!(
        "State refreshed: {} resource{} updated, {} resource{} unchanged",
        updated_count,
        if updated_count == 1 { "" } else { "s" },
        unchanged_count,
        if unchanged_count == 1 { "" } else { "s" },
    );
    if deposed_summary.total_generations == 0 {
        return format!("{base}.");
    }
    let reconciled = deposed_summary.removed_generations + deposed_summary.updated_generations;
    let unchanged_generations = deposed_summary
        .total_generations
        .saturating_sub(reconciled + deposed_summary.failed_generations);
    let failure_suffix = if deposed_summary.failed_generations == 0 {
        String::new()
    } else {
        format!(", {} failed", deposed_summary.failed_generations,)
    };
    format!(
        "{base}, {reconciled} deposed generation{} reconciled ({} removed, {} updated, {} unchanged){failure_suffix}.",
        if reconciled == 1 { "" } else { "s" },
        deposed_summary.removed_generations,
        deposed_summary.updated_generations,
        unchanged_generations,
    )
}

async fn refresh_existing_resources_until_cancelled(
    #[cfg(test)] runtime: &crate::runtime::CommandRuntime,
    provider: &dyn HostProvider,
    reads: Vec<carina_state::RefreshTarget>,
    cancel: &ShutdownToken,
) -> Result<(HashMap<ResourceId, Current>, HashSet<ResourceId>), AppError> {
    let mut managed_current = HashMap::new();
    let mut refreshed = HashSet::new();
    let mut read_iter = reads.into_iter();
    let mut in_flight = FuturesUnordered::new();
    let mut refresh_cancelled = false;
    let cleanup_loop = cancel.cleanup_aware_loop();

    loop {
        let cleanup_wait = match cleanup_loop.step() {
            LoopStep::Continue(wait) => wait,
            LoopStep::Abandon => {
                refresh_cancelled = true;
                break;
            }
        };
        match cleanup_wait.phase() {
            LoopShutdownPhase::Running => {}
            LoopShutdownPhase::Graceful => refresh_cancelled = true,
        }

        while !refresh_cancelled && in_flight.len() < 5 {
            let Some(target) = read_iter.next() else {
                break;
            };
            in_flight.push(async move {
                let id = target.id().clone();
                let fresh_state = provider
                    .read(
                        target.id(),
                        target.identifier(),
                        carina_core::provider::ReadRequest,
                    )
                    .await
                    .map_err(AppError::Provider)?
                    .into_state();
                Ok((id, fresh_state))
            });
        }

        if in_flight.is_empty() {
            break;
        }

        let draining = refresh_cancelled;
        #[cfg(test)]
        let next_in_flight = async {
            if draining {
                crate::commands::shared::cancellation_test_support::observe_refresh_drain_wait(
                    runtime, cancel,
                )
                .await;
            }
            in_flight.next().await
        };
        #[cfg(not(test))]
        let next_in_flight = in_flight.next();
        // A ready provider result is harvested before cleanup priority. If
        // refresh is already cancelled, the short-circuit below discards it.
        let next = cleanup_wait.until_cleanup_priority(next_in_flight);
        tokio::pin!(next);
        let next = if draining {
            next.await
        } else {
            tokio::select! {
                biased;
                next = &mut next => next,
                _ = cancel.cancelled() => {
                    refresh_cancelled = true;
                    continue;
                }
            }
        };
        let result: Result<(ResourceId, SnapshotState), AppError> = match next {
            CleanupInterrupted::Completed(Some(result)) => result,
            CleanupInterrupted::Completed(None) => break,
            CleanupInterrupted::Abandoned => {
                refresh_cancelled = true;
                break;
            }
        };

        if refresh_cancelled {
            continue;
        }

        let (id, state) = result?;
        refreshed.insert(id.clone());
        managed_current.insert(id, Current::from_snapshot(state));
    }

    drop(in_flight);
    drop(read_iter);

    if refresh_cancelled {
        return Err(AppError::Interrupted);
    }

    Ok((managed_current, refreshed))
}

async fn refresh_orphans_until_cancelled(
    #[cfg(test)] runtime: &crate::runtime::CommandRuntime,
    provider: &dyn HostProvider,
    loaded: carina_state::RefreshableOrphans,
    state_file: Option<&StateFile>,
    schemas: &carina_core::schema::SchemaRegistry,
    cancel: &ShutdownToken,
) -> Result<(LoadedOrphans, HashSet<ResourceId>), AppError> {
    let mut entries = loaded.into_iter();
    let mut in_flight = FuturesUnordered::new();
    let mut refreshed_orphans = LoadedOrphans::default();
    let mut refreshed = HashSet::new();
    let mut refresh_cancelled = false;
    let cleanup_loop = cancel.cleanup_aware_loop();

    loop {
        let cleanup_wait = match cleanup_loop.step() {
            LoopStep::Continue(wait) => wait,
            LoopStep::Abandon => {
                refresh_cancelled = true;
                break;
            }
        };
        match cleanup_wait.phase() {
            LoopShutdownPhase::Running => {}
            LoopShutdownPhase::Graceful => refresh_cancelled = true,
        }

        while !refresh_cancelled && in_flight.len() < 5 {
            let Some((id, loaded)) = entries.next() else {
                break;
            };
            let provider_read = match loaded.current() {
                Current::Absent(_state) => false,
                Current::Present(_present) => true,
                Current::CreateInFlight(_pending) => false,
                Current::CreateOutcomeUnknown(_unknown) => false,
                Current::MissingIdentifier(_state) => false,
            };
            in_flight.push(async move {
                let loaded =
                    refresh_loaded_orphan_with_retry(provider, loaded, state_file, schemas)
                        .await
                        .map_err(AppError::Provider)?;
                Ok((id, loaded, provider_read))
            });
        }

        if in_flight.is_empty() {
            break;
        }

        let draining = refresh_cancelled;
        #[cfg(test)]
        let next_in_flight = async {
            if draining {
                crate::commands::shared::cancellation_test_support::observe_refresh_drain_wait(
                    runtime, cancel,
                )
                .await;
            }
            in_flight.next().await
        };
        #[cfg(not(test))]
        let next_in_flight = in_flight.next();
        let next = cleanup_wait.until_cleanup_priority(next_in_flight);
        tokio::pin!(next);
        let next = if draining {
            next.await
        } else {
            tokio::select! {
                biased;
                next = &mut next => next,
                _ = cancel.cancelled() => {
                    refresh_cancelled = true;
                    continue;
                }
            }
        };
        let result: Result<(ResolvedResourceId, Orphan, bool), AppError> = match next {
            CleanupInterrupted::Completed(Some(result)) => result,
            CleanupInterrupted::Completed(None) => break,
            CleanupInterrupted::Abandoned => {
                refresh_cancelled = true;
                break;
            }
        };

        if refresh_cancelled {
            continue;
        }
        let (id, loaded, provider_read) = result?;
        if provider_read {
            refreshed.insert(id.as_inner().clone());
        }
        refreshed_orphans.insert(id, loaded);
    }

    drop(in_flight);
    drop(entries);
    if refresh_cancelled {
        return Err(AppError::Interrupted);
    }
    Ok((refreshed_orphans, refreshed))
}

fn warn_missing_provider_identifier(color_mode: crate::output_style::ColorMode, id: &ResourceId) {
    eprintln!(
        "{}",
        format!(
            "Warning: {id}: saved state has no provider identifier and was not refreshed; the row was preserved. Add a `removed` block and apply it, then add an `import` block with the real provider identifier to restore management."
        )
        .yellow(color_mode)
    );
}

type DeposedRefreshTarget = carina_state::RefreshableDeposed;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DeposedRefreshSummary {
    total_generations: u32,
    removed_generations: u32,
    updated_generations: u32,
    failed_generations: u32,
}

async fn refresh_deposed_generations_until_cancelled<P>(
    color_mode: crate::output_style::ColorMode,
    provider: &P,
    refresh_rows: &carina_state::RefreshRows,
    state: &mut carina_state::StateFile,
    desired_resources: &[ResolvedResource],
    schemas: &carina_core::schema::SchemaRegistry,
    cancel: &ShutdownToken,
) -> Result<DeposedRefreshSummary, AppError>
where
    P: HostProvider + HostNormalizer + ?Sized,
{
    let targets: Vec<_> = refresh_rows.deposed_targets(state).collect();
    let mut summary = DeposedRefreshSummary {
        total_generations: targets.len() as u32,
        removed_generations: 0,
        updated_generations: 0,
        failed_generations: 0,
    };
    let cleanup_loop = cancel.cleanup_aware_loop();

    for target in targets {
        let cleanup_wait = match cleanup_loop.step() {
            LoopStep::Continue(wait) => wait,
            LoopStep::Abandon => return Err(AppError::Interrupted),
        };
        match cleanup_wait.phase() {
            LoopShutdownPhase::Running => {}
            LoopShutdownPhase::Graceful => return Err(AppError::Interrupted),
        }

        let read_target = match target.read_target() {
            Some(target) => target,
            None => {
                eprintln!(
                    "{}",
                    format!(
                        "Warning: {} {}: saved deposed generation {} has no provider identifier and was not refreshed; the generation was preserved. Apply a matching `removed` block to abandon it from state.",
                        target.id(),
                        deposed_state_marker(&target.generation().key, &target.generation().identifier),
                        target.generation().key,
                    )
                    .yellow(color_mode)
                );
                summary.failed_generations += 1;
                continue;
            }
        };

        let read_result = match cleanup_wait
            .until_cleanup_priority(provider.read(
                read_target.id(),
                read_target.identifier(),
                carina_core::provider::ReadRequest,
            ))
            .await
        {
            CleanupInterrupted::Completed(result) => result,
            CleanupInterrupted::Abandoned => return Err(AppError::Interrupted),
        };
        match cancel.phase() {
            ShutdownPhase::Running => {}
            ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
                return Err(AppError::Interrupted);
            }
        }

        let fresh_state = match read_result {
            Ok(outcome) => outcome.into_state(),
            Err(err) => {
                eprintln!(
                    "{}",
                    format!(
                        "Warning: failed refreshing {}.{} {} {}: {}",
                        target.row_id().provider,
                        target.row_id().resource_type,
                        target.row_id().identity(),
                        deposed_state_marker(
                            &target.generation().key,
                            &target.generation().identifier
                        ),
                        err
                    )
                    .yellow(color_mode)
                );
                summary.failed_generations += 1;
                continue;
            }
        };

        if !fresh_state.exists {
            state.remove_deposed_generation(
                &target.row_id().provider,
                &target.row_id().resource_type,
                target.row_id().identity().as_str(),
                &target.generation().key,
            );
            summary.removed_generations += 1;
            println!(
                "  {} \"{}\" {}:",
                target.id().display_type().cyan(color_mode),
                target.id().identity_display(),
                deposed_state_marker(&target.generation().key, &target.generation().identifier)
            );
            println!("    {} resource no longer exists", "-".red(color_mode));
            println!();
            continue;
        }

        let desired_resource = desired_resource_for_deposed(desired_resources, &target);
        let masking_resource = desired_resource
            .cloned()
            .unwrap_or_else(|| synthetic_deposed_resource(&target));
        let mut fresh_state = fresh_state;
        normalize_deposed_read_state(
            provider,
            &target,
            &masking_resource,
            &mut fresh_state,
            schemas,
        )
        .await?;
        match cancel.phase() {
            ShutdownPhase::Running => {}
            ShutdownPhase::Graceful | ShutdownPhase::CleanupPriority => {
                return Err(AppError::Interrupted);
            }
        }
        let schema = schemas
            .get_for(&masking_resource)
            .map(|schema| schema.schema().as_schema());
        let attributes = target
            .generation()
            .refreshed_attributes_for_resource_and_schema(
                &masking_resource,
                schema,
                &fresh_state.attributes,
            )
            .map_err(|source| {
                AppError::from_resource_state_encoding(target.row_id().as_inner().clone(), source)
            })?;

        if attributes.as_persisted() == target.generation().persisted_attributes() {
            continue;
        }
        summary.updated_generations += 1;

        let updated = target
            .generation()
            .clone()
            .with_refreshed_attributes(attributes);
        state.upsert_deposed_generation(
            &target.row_id().provider,
            &target.row_id().resource_type,
            target.row_id().identity(),
            target.row_id().provider_instance.clone(),
            updated,
        )?;
        println!(
            "  {} \"{}\" {}:",
            target.id().display_type().cyan(color_mode),
            target.id().identity_display(),
            deposed_state_marker(&target.generation().key, &target.generation().identifier)
        );
        println!("    {} attributes refreshed", "~".yellow(color_mode));
        println!();
    }

    Ok(summary)
}

fn desired_resource_for_deposed<'a>(
    desired_resources: &'a [ResolvedResource],
    target: &DeposedRefreshTarget,
) -> Option<&'a ResolvedResource> {
    desired_resources.iter().find(|resource| {
        resource.id.provider == target.row_id().provider
            && resource.id.resource_type == target.row_id().resource_type
            && resource.id.identity_str() == Some(target.row_id().identity().as_str())
            && resource.id.provider_instance == target.generation().provider_instance
    })
}

fn synthetic_deposed_resource(target: &DeposedRefreshTarget) -> ResolvedResource {
    // The generation retains its persisted hash shapes. This resource only
    // identifies the schema/route and never contains historical values.
    ResolvedResource::from_id(target.id().clone())
}

async fn normalize_deposed_read_state<P>(
    provider: &P,
    target: &DeposedRefreshTarget,
    resource: &ResolvedResource,
    fresh_state: &mut SnapshotState,
    schemas: &carina_core::schema::SchemaRegistry,
) -> Result<(), HostError>
where
    P: HostNormalizer + ?Sized,
{
    let mut states = HashMap::from([(target.id().as_inner().clone(), fresh_state.clone())]);
    let saved_attrs = deposed_saved_attrs(target).lift(schemas);
    carina_core::provider::hydrate_host_provider_states(
        provider,
        &mut states,
        saved_attrs.as_provider_saved_attrs(),
    )
    .await?;

    if let Some(normalized) = states.remove(target.id().as_inner()) {
        *fresh_state = normalized;
    }
    if let Some(schema) = schemas.get_for(resource.as_resource()) {
        carina_core::utils::lift_state_enum_leaves(&mut fresh_state.attributes, schema.as_schema());
    }
    Ok(())
}

fn deposed_saved_attrs(target: &DeposedRefreshTarget) -> RawSavedAttrs {
    RawSavedAttrs::from_persisted(
        HashMap::from([(
            target.id().as_inner().clone(),
            target.generation().persisted_attributes().clone(),
        )]),
        // Deposed generations predate per-instance nested write-only provenance.
        HashMap::new(),
    )
}

/// Compare old state with fresh provider state for a single resource,
/// display any changes, and update the state file accordingly.
///
/// When `resource` is `Some`, current desired metadata such as directives and
/// dependencies is rebuilt. Authoring keeps the prior authored paths that the
/// config still sets, plus config paths whose fresh value already equals the
/// config. Pending removals stay while the fresh read still holds them or the
/// config value at that position is not yet known. A removal inside a list is
/// retried by comparing the whole list rather than a guessed element.
/// When `None`, the existing orphan row keeps every host-owned field and only
/// its provider-observed state is replaced.
///
/// `label_suffix` is appended to the resource header (e.g., `" (orphan)"`).
#[derive(Default)]
struct StateRefreshCounts {
    updated: u32,
    unchanged: u32,
}

#[allow(clippy::too_many_arguments)]
fn diff_display_update_resource_with_provider(
    color_mode: crate::output_style::ColorMode,
    id: &ResolvedResourceId,
    fresh_current: &Current,
    state: &mut carina_state::StateFile,
    resource: Option<&ResolvedResource>,
    final_desired: Option<&crate::wiring::ReleaseWitness>,
    schemas: &carina_core::schema::SchemaRegistry,
    provider: &ProviderRouter,
    label_suffix: &str,
    counts: &mut StateRefreshCounts,
) -> Result<(), AppError> {
    let identity = id.identity();
    let existing = state.find_resource(&id.provider, &id.resource_type, id.identity_str());
    let existing_rs = match existing {
        Some(rs) => rs,
        None => return Ok(()),
    };
    let (fresh_state, exists) = match StateCommandCurrent::from(fresh_current) {
        StateCommandCurrent::State { state, kind } => {
            let exists = match kind {
                StateCommandStateKind::Absent => false,
                StateCommandStateKind::Present | StateCommandStateKind::MissingIdentifier => true,
            };
            (state, exists)
        }
        StateCommandCurrent::CreateInFlight(pending) => {
            counts.unchanged += 1;
            println!(
                "  {} \"{}\"{}:",
                id.display_type().cyan(color_mode),
                identity,
                label_suffix,
            );
            println!("    {}", create_in_flight_status(pending));
            println!();
            return Ok(());
        }
        StateCommandCurrent::CreateOutcomeUnknown(unknown) => {
            counts.unchanged += 1;
            println!(
                "  {} \"{}\"{}:",
                id.display_type().cyan(color_mode),
                identity,
                label_suffix,
            );
            println!("    {}", create_outcome_unknown_status(unknown));
            println!();
            return Ok(());
        }
    };

    let resolved_comparison = provider.comparison_for(schemas, id.as_inner())?;
    let owner_schema = resolved_comparison.owner_schema();
    let (refreshed_resource_state, has_changes, changes) = resolved_comparison
        .context()
        .with_observation(|comparison| {
            let resource_schema = Some(owner_schema.schema().as_schema());

            let refreshed_resource_state = if exists {
                match resource {
                    Some(resource) => Some(
                        crate::wiring::write_resource_state(
                            resource,
                            carina_state::ResourceStateWrite::Provider {
                                state: fresh_state,
                                basis: RowBasis::Carried,
                            },
                            Some(existing_rs),
                            resource_schema,
                            final_desired,
                            None,
                            comparison,
                        )
                        .map_err(|source| {
                            AppError::from_resource_state_encoding(resource.id.clone(), source)
                        })?,
                    ),
                    None => {
                        let refreshable = existing_rs.refreshable().ok_or_else(|| {
                            AppError::Config(format!(
                                "Cannot refresh in-flight resource state for {}",
                                id.as_inner()
                            ))
                        })?;
                        Some(
                            refreshable
                                .refreshed_from_provider_state(fresh_state, resource_schema)
                                .map_err(|source| {
                                    AppError::from_resource_state_encoding(
                                        id.as_inner().clone(),
                                        source,
                                    )
                                })?,
                        )
                    }
                }
            } else {
                None
            };

            // Build old attributes as DSL values for comparison
            let old_attrs = carina_core::resource::CanonicalComparisonAttributes::canonicalize(
                existing_rs
                    .persisted_attributes()
                    .map(PersistedAttributes::to_values)
                    .unwrap_or_default(),
                owner_schema.schema().as_schema(),
            );
            let refreshed_attrs =
                carina_core::resource::CanonicalComparisonAttributes::canonicalize(
                    refreshed_resource_state
                        .as_ref()
                        .and_then(ResourceState::persisted_attributes)
                        .map(PersistedAttributes::to_values)
                        .unwrap_or_default(),
                    owner_schema.schema().as_schema(),
                );

            let old_display = existing_rs
                .persisted_attributes()
                .map(|attributes| {
                    attributes.rendered_comparison_attributes(owner_schema.schema().as_schema())
                })
                .unwrap_or_default();
            let new_display = refreshed_resource_state
                .as_ref()
                .and_then(ResourceState::persisted_attributes)
                .map(|attributes| {
                    attributes.rendered_comparison_attributes(owner_schema.schema().as_schema())
                })
                .unwrap_or_default();
            let mut has_changes = false;
            let mut changes: Vec<String> = Vec::new();

            if !exists {
                // Resource was deleted externally
                has_changes = true;
                changes.push(format!(
                    "    {} resource no longer exists",
                    "-".red(color_mode)
                ));
            } else {
                // Check for modified, added, and removed attributes
                let mut all_keys: HashSet<&String> = old_attrs.keys().collect();
                all_keys.extend(refreshed_attrs.keys());

                let mut sorted_keys: Vec<&&String> = all_keys.iter().collect();
                sorted_keys.sort();

                for key in sorted_keys {
                    let old_val = old_attrs.get(key);
                    let new_val = refreshed_attrs.get(key);

                    match (old_val, new_val) {
                        (Some(old), Some(new))
                            if !carina_core::diff_helpers::resource_attribute_values_equal(
                                old,
                                new,
                                Some(owner_schema.schema()),
                                key,
                                comparison,
                            ) =>
                        {
                            has_changes = true;
                            changes.push(format!(
                                "    {} {}: {} {} {}",
                                "~".yellow(color_mode),
                                RenderedKey::from_raw(key),
                                old_display[*key].to_string().red(color_mode),
                                "\u{2192}".dimmed(color_mode),
                                new_display[*key].to_string().green(color_mode),
                            ));
                        }
                        (Some(_old), None) => {
                            has_changes = true;
                            changes.push(format!(
                                "    {} {}: {}",
                                "-".red(color_mode),
                                RenderedKey::from_raw(key),
                                old_display[*key].to_string().red(color_mode),
                            ));
                        }
                        (None, Some(_new)) => {
                            has_changes = true;
                            changes.push(format!(
                                "    {} {}: {}",
                                "+".green(color_mode),
                                RenderedKey::from_raw(key),
                                new_display[*key].to_string().green(color_mode),
                            ));
                        }
                        _ => {}
                    }
                }
            }

            Ok::<_, AppError>((refreshed_resource_state, has_changes, changes))
        })??;

    if has_changes {
        counts.updated += 1;
        println!(
            "  {} \"{}\"{}:",
            id.display_type().cyan(color_mode),
            identity,
            label_suffix,
        );
        for change in &changes {
            println!("{}", change);
        }
        println!();
    } else {
        counts.unchanged += 1;
    }

    // Update state with refreshed data
    if let Some(resource_state) = refreshed_resource_state {
        state.upsert_resource(resource_state)?;
    } else {
        state.remove_resource(&id.provider, &id.resource_type, identity.as_str());
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn diff_display_update_resource(
    color_mode: crate::output_style::ColorMode,
    id: &ResolvedResourceId,
    fresh_current: &Current,
    state: &mut carina_state::StateFile,
    resource: Option<&ResolvedResource>,
    schemas: &carina_core::schema::SchemaRegistry,
    label_suffix: &str,
    counts: &mut StateRefreshCounts,
) -> Result<(), AppError> {
    let (schemas, provider) =
        carina_core::provider::comparison_fixture_for_test(schemas, std::iter::once(id.as_inner()));
    let final_desired = crate::wiring::ReleaseWitness::for_test(
        resource
            .into_iter()
            .map(|resource| (resource.id.clone(), resource.attributes.clone())),
    );
    diff_display_update_resource_with_provider(
        color_mode,
        id,
        fresh_current,
        state,
        resource,
        Some(&final_desired),
        &schemas,
        &provider,
        label_suffix,
        counts,
    )
}

#[cfg(test)]
mod tests {
    use crate::test_support::StoredAuthoringAssertions;
    mod retained_secret_measurements;

    use carina_core::provider::{Provider, ProviderNormalizer};
    use carina_core::resource::SnapshotValue;
    #[test]
    fn provider_text_state_attribute_display_sanitizes_keys_and_enum_values() {
        let raw = format!("\x1b[2J\u{9b}{}", "x".repeat(20 * 1024));
        let mut output = String::new();
        super::format_attributes_for_show(
            &mut output,
            &PersistedAttributes::from_typed_persisted_wire_values(
                std::collections::HashMap::from([(
                    raw.clone(),
                    carina_core::resource::Value::Concrete(
                        carina_core::resource::ConcreteValue::enum_identifier(&raw),
                    ),
                )]),
            )
            .unwrap(),
            "",
        );
        assert!(!output.contains(['\x1b', '\u{9b}']));
        assert!(output.contains("truncated,"));
    }

    use super::*;
    use crate::commands::shared::cancellation_test_support::{
        CancellationFixtureBase, install_refresh_drain_barrier,
    };
    use crate::provider_upstream_test_support::{
        ProviderConfigCaptureFactory, provider_default_tags_local_resource_fixture,
        provider_default_tags_missing_upstream_fixture, provider_upstream_fixture,
    };
    use carina_core::parser::parse_file;
    use carina_core::parser::{CompareOp, ValidateExpr};
    use carina_core::provider::{
        BoxFuture, CreateRequest, ProviderError, ProviderResult, ReadRequest, Sent, UpdateRequest,
    };
    use carina_core::resource::{
        ConcreteValue, DeferredValue, LiveComposition, LiveCompositionArgument,
        LiveCompositionSignature, PendingModuleConstraint, Resource,
    };
    use carina_core::schema::{
        AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry, StructField,
    };
    use carina_state::{DeposedInstance, DeposedKey};
    use indexmap::IndexMap;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    const LEGACY_SECRET_PREFIX: &str = "_secret:argon2:";

    fn resolved(resource: Resource) -> ResolvedResource {
        ResolvedResource::new((resource).into_value_snapshot())
    }

    fn absolute_binding(name: &str) -> carina_core::resource::AbsoluteBindingAddress {
        carina_core::resource::absolute_binding_address_for_test(name)
    }

    fn resolve_file_for_test<E>(
        parsed: carina_core::parser::ExpandedFile<E>,
        _base_dir: &carina_core::paths::ResolvedPath,
    ) -> carina_core::parser::ExpandedFile<E> {
        parsed
    }

    fn resolve_authored_file_for_test<E>(
        parsed: carina_core::parser::File<E>,
        base_dir: &carina_core::paths::ResolvedPath,
    ) -> carina_core::parser::ExpandedFile<
        <E::Absolute as carina_core::parser::IntoExpandedExportParam<
            carina_core::resource::AbsoluteBindingAddress,
        >>::Expanded,
    >
    where
        E: carina_core::parser::ResolveExportBindingPhase<carina_core::resource::ParserPlaceholder>,
        E::Absolute: carina_core::parser::IntoExpandedExportParam<
                carina_core::resource::AbsoluteBindingAddress,
            >,
    {
        carina_core::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            |session| {
                carina_core::module_resolver::resolve_modules_with_providerless_config(
                    carina_core::config_loader::RootDirectoryParse::from_parsed_for_test(parsed),
                    base_dir,
                    session,
                    &SchemaRegistry::new(),
                    carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
                )
                .expect("test fixture crosses module resolution")
            },
        )
        .into_expanded(
            &carina_core::schema::SchemaRegistry::new(),
            &carina_core::parser::ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("test fixture contains no leftover parser placeholders")
    }

    fn saved_composition_argument(value: Value) -> LiveCompositionArgument {
        LiveCompositionArgument::from_value(
            carina_core::resource::PublicValue::admit(value).unwrap(),
            carina_core::validation::resolve_consumer_static_type_for_signature(
                &carina_core::parser::TypeExpr::String,
                &carina_core::parser::ProviderContext::new(
                    carina_core::EnvironmentSnapshot::empty(),
                ),
            ),
            carina_core::parser::ArgumentOrigin::Defaulted,
        )
    }

    fn structural_legacy_secret(hash_hex: &str) -> serde_json::Value {
        json!({
            carina_core::value::PERSISTED_SECRET_KEY:
                format!("argon2-legacy:73616c74:{hash_hex}"),
        })
    }

    fn structural_secret_digest(value: &serde_json::Value) -> &str {
        let object = value.as_object().expect("secret is a structural object");
        assert_eq!(object.len(), 1);
        object
            .get(carina_core::value::PERSISTED_SECRET_KEY)
            .and_then(serde_json::Value::as_str)
            .expect("secret tag carries a digest")
    }

    #[test]
    fn state_refresh_counts_reference_form_equivalent_value_as_unchanged() {
        let color_mode = crate::output_style::ColorMode::Plain;
        use carina_core::provider::{ProviderRouter, ReferenceScope};
        use carina_core::schema::{
            ReferenceForm, ReferenceForms, ReferenceTemplate, TypeIdentity, ValidatedConfigSchema,
            ValidatedProviderSchemaWitness,
        };

        let identity = TypeIdentity::new(Some("aws"), ["lambda", "Function"], "Name");
        let schema = ResourceSchema::new("lambda.Permission").attribute(
            AttributeSchema::optional(
                "function_name",
                AttributeType::refined_string(Some(identity.clone()), None, None, None),
            )
            .build(),
        );
        let forms = ReferenceForms::from([(
            identity,
            ReferenceForm::Template {
                long: ReferenceTemplate::new(
                    "arn:{partition}:lambda:{region}:{account}:function:{name}",
                )
                .expect("valid reference template"),
            },
        )]);
        let witness = ValidatedProviderSchemaWitness::new(
            vec![schema.validate().expect("valid schema")],
            ValidatedConfigSchema::default(),
            forms,
            Vec::new(),
        )
        .expect("valid provider schema witness");
        let mut schemas = SchemaRegistry::new();
        schemas
            .insert_provider_witness("aws", &witness)
            .expect("fixture owner has one validated witness");

        let desired = resolved(
            Resource::with_provider("aws", "lambda.Permission", "invoke", None).with_attribute(
                "function_name",
                Value::Concrete(ConcreteValue::String("processor".into())),
            ),
        );
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("lambda.Permission", "invoke", "aws", "permission-id")
                    .expect("fixture identifier is non-empty")
                    .with_attribute(
                        "function_name",
                        json!("arn:aws:lambda:us-east-1:123456789012:function:processor"),
                    ),
            )
            .expect("state fixture is valid");
        let fresh = Current::from_state(
            State::<carina_core::resource::NoPlaceholder>::existing(
                desired.id.clone(),
                HashMap::from([(
                    "function_name".to_string(),
                    Value::Concrete(ConcreteValue::String("processor".into())),
                )]),
            )
            .with_identifier("permission-id"),
        );
        let mut provider = ProviderRouter::new();
        provider.add_provider(
            "aws".to_string(),
            crate::provider_text_fixtures::initialized_with_scope(
                Box::new(
                    carina_provider_mock::ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider(),
                ),
                ReferenceScope::available("aws", "us-east-1", "123456789012")
                    .expect("fixture scope is valid"),
            ),
        );
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource_with_provider(
            color_mode,
            &ResolvedResourceId::new(desired.id.clone()),
            &fresh,
            &mut state,
            Some(&desired),
            None,
            &schemas,
            &provider,
            "",
            &mut counts,
        )
        .expect("state refresh comparison succeeds");

        assert_eq!(counts.updated, 0);
        assert_eq!(counts.unchanged, 1);
    }

    struct ModuleConstraintRefreshBackend {
        state: StateFile,
    }

    fn non_empty_refresh_backend(provider: &str) -> ModuleConstraintRefreshBackend {
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("test.resource", "orphan", provider, "orphan")
                    .expect("fixture identifier is non-empty"),
            )
            .unwrap();
        ModuleConstraintRefreshBackend { state }
    }

    #[async_trait::async_trait]
    impl StateBackend for ModuleConstraintRefreshBackend {
        fn cleanup_budget(&self) -> carina_core::shutdown::CleanupBudget {
            carina_core::shutdown::CleanupBudget::TWO_SECOND
        }

        async fn read_state(&self) -> carina_state::BackendResult<Option<carina_state::StateFile>> {
            Ok(Some(self.state.clone()))
        }

        async fn read_state_bytes(
            &self,
        ) -> carina_state::BackendResult<Option<carina_state::RawState>> {
            carina_state::RawState::from_state(&self.state, "module constraint test state")
                .map(Some)
        }

        async fn write_state(
            &self,
            _state: &StateFile,
            _section: &carina_core::shutdown::CleanupSection,
        ) -> carina_state::BackendResult<()> {
            Ok(())
        }

        async fn acquire_lock(
            &self,
            operation: &str,
            section: carina_core::shutdown::CleanupSection,
        ) -> carina_state::BackendResult<carina_state::HeldLock> {
            Ok(carina_state::HeldLock::for_test_with_section(
                LockInfo::for_test(operation),
                section,
            ))
        }

        async fn release_lock(
            &self,
            _lock: &carina_state::HeldLock,
        ) -> carina_state::BackendResult<()> {
            Ok(())
        }

        async fn renew_lock(
            &self,
            lock: &carina_state::HeldLock,
        ) -> carina_state::BackendResult<carina_state::HeldLock> {
            Ok(lock.renewed_for_test())
        }

        async fn write_state_locked(
            &self,
            state: &StateFile,
            _lock: &carina_state::HeldLock,
        ) -> carina_state::BackendResult<()> {
            self.write_state(state, &carina_core::shutdown::testing::cleanup_section())
                .await
        }

        async fn force_unlock(&self, _lock_id: &str) -> carina_state::BackendResult<()> {
            Ok(())
        }

        async fn storage_readiness(
            &self,
        ) -> carina_state::BackendResult<carina_state::StorageReadiness> {
            Ok(carina_state::StorageReadiness::Ready)
        }
    }

    #[tokio::test]
    async fn state_refresh_resolves_provider_config_from_upstream_state_before_construction() {
        let (_temp, downstream, parsed) = provider_upstream_fixture();
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
        );
        let received_role_arn = Arc::new(Mutex::new(None));
        let provider_configs = parsed.providers.clone();
        let validated_config = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(ProviderConfigCaptureFactory {
                received_role_arn: Arc::clone(&received_role_arn),
            })],
            &provider_configs,
        );
        let backend = non_empty_refresh_backend("test");

        run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        .expect("state refresh must construct the provider from resolved upstream attributes");

        assert_eq!(
            *received_role_arn.lock().unwrap(),
            Some(Value::Concrete(ConcreteValue::String(
                "arn:aws:iam::123456789012:role/upstream".into()
            )))
        );
    }

    #[tokio::test]
    async fn state_refresh_provider_resolution_ignores_unrelated_missing_upstream_state() {
        let (_temp, downstream, _) = provider_upstream_fixture();
        let unrelated = downstream.parent().unwrap().join("unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(
            unrelated.join("main.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        std::fs::write(
            downstream.join("unrelated.crn"),
            "let unrelated = upstream_state { source = '../unrelated' }\n",
        )
        .unwrap();
        let parsed = load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .unwrap()
        .parsed
        .into_parsed();
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
        );
        let received_role_arn = Arc::new(Mutex::new(None));
        let provider_configs = parsed.providers.clone();
        let validated_config = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(ProviderConfigCaptureFactory { received_role_arn })],
            &provider_configs,
        );
        let backend = non_empty_refresh_backend("test");
        run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        .expect("state refresh must not load an upstream unused by provider configuration");
    }

    #[tokio::test]
    async fn state_refresh_provider_resolution_reports_referenced_missing_upstream_state() {
        let (_temp, downstream, parsed) = provider_upstream_fixture();
        std::fs::remove_file(
            downstream
                .parent()
                .unwrap()
                .join("upstream")
                .join(carina_state::LocalBackend::DEFAULT_STATE_FILE),
        )
        .unwrap();
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
        );
        let received_role_arn = Arc::new(Mutex::new(None));
        let provider_configs = parsed.providers.clone();
        let validated_config = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(ProviderConfigCaptureFactory { received_role_arn })],
            &provider_configs,
        );
        let backend = non_empty_refresh_backend("test");

        let error = match run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        {
            Ok(_) => panic!("state refresh must fail when provider-referenced state is missing"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("upstream_state 'mgmt'"), "{message}");
        assert!(message.contains("no state found"), "{message}");
        assert!(
            message.contains("required by provider 'test' attribute 'role_arn'"),
            "{message}"
        );
        let AppError::ProviderReferencedUpstream { error: source, .. } = &error else {
            panic!("provider-reference context must remain a typed AppError: {error:?}");
        };
        assert!(
            matches!(source.as_ref(), AppError::Config(_)),
            "the wrapped source must remain the original typed upstream error: {source:?}"
        );
        assert_eq!(message.matches("no state found").count(), 1, "{message}");
        assert!(std::error::Error::source(&error).is_none());
    }

    #[tokio::test]
    async fn state_refresh_without_downstream_state_ignores_missing_provider_upstream() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let (_temp, downstream, parsed) = provider_upstream_fixture();
        std::fs::remove_file(
            downstream
                .parent()
                .unwrap()
                .join("upstream")
                .join(carina_state::LocalBackend::DEFAULT_STATE_FILE),
        )
        .unwrap();
        let backend =
            crate::commands::local_backend_for_test(downstream.join("missing-local-state.json"));
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();
        let validated_config = providers
            .validate_read_only_config(
                carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
                &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
                &[],
            )
            .unwrap();

        run_state_refresh_locked(
            validated_config,
            backend.as_ref(),
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        .expect("state refresh must return before resolving providers when no local state exists");
    }

    #[tokio::test]
    async fn state_refresh_allows_default_tags_referencing_local_computed_attributes() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let (_temp, base_dir, parsed) = provider_default_tags_local_resource_fixture();
        let backend = non_empty_refresh_backend("mock");
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();
        let validated_config = providers
            .validate_read_only_config(
                carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
                &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
                &[],
            )
            .unwrap();

        run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        .expect("state refresh must defer provider default tags until resource normalization");
    }

    #[tokio::test]
    async fn state_refresh_ignores_missing_upstream_referenced_only_by_default_tags() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let (_temp, base_dir, parsed) = provider_default_tags_missing_upstream_fixture();
        let backend = non_empty_refresh_backend("mock");
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();
        let validated_config = providers
            .validate_read_only_config(
                carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed),
                &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
                &[],
            )
            .unwrap();

        run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        .expect("state refresh must not load upstream state used only by default tags");
    }

    #[tokio::test]
    async fn state_bucket_delete_prepares_resolved_upstream_provider_config() {
        let (_temp, downstream, parsed) = provider_upstream_fixture();
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
        );
        let inputs = load_state_bucket_delete_provider_inputs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .expect("state bucket delete provider inputs must resolve");
        let received_role_arn = Arc::new(Mutex::new(None));
        let ctx = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            (),
            vec![Box::new(ProviderConfigCaptureFactory {
                received_role_arn: Arc::clone(&received_role_arn),
            })],
            &parsed.providers,
        );
        create_state_bucket_delete_provider(
            &ctx,
            inputs.configs(),
            "test",
            &provider_mod::ProviderPlan::state_only(),
        )
        .await
        .expect("state bucket delete must create from the resolved value");

        assert_eq!(
            received_role_arn.lock().unwrap().as_ref(),
            Some(&Value::Concrete(ConcreteValue::String(
                "arn:aws:iam::123456789012:role/upstream".into()
            )))
        );
    }

    #[tokio::test]
    async fn bucket_delete_resolves_provider_secrets() {
        use carina_core::parser::{ProviderConfiguration, ProviderConfigurations};
        use carina_core::schema::{AttributeType, SecretRequirement, ValidatedConfigSchema};
        for optional in [false, true] {
            for value in [Some("private-provider-token"), None, Some("")] {
                let directory = tempfile::tempdir().unwrap();
                std::fs::write(directory.path().join("main.crn"), "").unwrap();
                std::fs::write(
                    directory.path().join("providers.crn"),
                    r#"provider acme { api_token = env("FOO_TOKEN") }"#,
                )
                .unwrap();
                std::fs::write(directory.path().join("backend.crn"), "backend local {}\n").unwrap();
                let context = ProviderContext::new(carina_core::EnvironmentSnapshot::new(
                    value.map(|value| ("FOO_TOKEN".into(), value.into())),
                ))
                .with_config_schema(
                    "acme",
                    ValidatedConfigSchema::builder()
                        .secret_attribute(
                            "api_token",
                            AttributeType::string(),
                            if optional {
                                SecretRequirement::Optional
                            } else {
                                SecretRequirement::Required
                            },
                        )
                        .build()
                        .unwrap(),
                );
                let root = carina_core::paths::ResolvedPath::new(directory.path()).unwrap();
                let schemas = carina_core::schema::SchemaRegistry::new();
                let loaded = load_configuration_with_config(&root, &context, &schemas).unwrap();
                let parsed = resolve_authored_file_for_test(loaded.parsed.into_parsed(), &root);
                let result = load_state_bucket_delete_provider_inputs(
                    &crate::test_support::TestCommandRuntime::new()
                        .with_environment(context.environment.clone()),
                    &parsed,
                    &root,
                    &context,
                    &schemas,
                    &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
                )
                .await;
                if value == Some("private-provider-token") {
                    assert!(
                        result
                            .unwrap()
                            .configs()
                            .configurations()
                            .first()
                            .unwrap()
                            .attributes()["api_token"]
                            .secret_payload()
                            .is_some()
                    );
                } else {
                    let error = match result {
                        Ok(_) => panic!("missing credential must fail before construction"),
                        Err(error) => error,
                    };
                    assert!(error.to_string().contains("secret attribute api_token reads environment variable FOO_TOKEN, which is"), "{error}");
                }
            }
        }
    }

    #[tokio::test]
    async fn bucket_delete_receives_preread_defaults() {
        use carina_core::parser::{ProviderConfiguration, ProviderConfigurations};
        use carina_core::schema::{AttributeType, SecretRequirement, ValidatedConfigSchema};
        for optional in [false, true] {
            for value in [Some("private-provider-token"), None, Some("")] {
                let directory = tempfile::tempdir().unwrap();
                for (file, source) in [
                    ("main.crn", ""),
                    (
                        "providers.crn",
                        r#"provider acme { source = "file:///test-providers/acme.wasm" }"#,
                    ),
                    ("backend.crn", "backend local {}"),
                ] {
                    std::fs::write(directory.path().join(file), source).unwrap();
                }
                let context = ProviderContext::new(carina_core::EnvironmentSnapshot::new(
                    value.map(|value| ("ACME_TOKEN".into(), value.into())),
                ))
                .with_config_schema(
                    "acme",
                    ValidatedConfigSchema::builder()
                        .secret_attribute(
                            "api_token",
                            AttributeType::string(),
                            if optional {
                                SecretRequirement::Optional
                            } else {
                                SecretRequirement::Required
                            },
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
                    std::collections::BTreeMap::from([
                        (
                            "api_token".into(),
                            vec!["ACME_TOKEN".into(), "ACME_TOKEN_FALLBACK".into()],
                        ),
                        ("opt_token".into(), vec!["OPT_TOKEN".into()]),
                    ]),
                )
                .unwrap();
                let root = carina_core::paths::ResolvedPath::new(directory.path()).unwrap();
                let schemas = carina_core::schema::SchemaRegistry::new();
                let loaded = load_configuration_with_config(&root, &context, &schemas).unwrap();
                let parsed = resolve_authored_file_for_test(loaded.parsed.into_parsed(), &root);
                let result = load_state_bucket_delete_provider_inputs(
                    &crate::test_support::TestCommandRuntime::new()
                        .with_environment(context.environment.clone()),
                    &parsed,
                    &root,
                    &context,
                    &schemas,
                    &crate::wiring::test_credential_catalog(),
                )
                .await;
                if value == Some("private-provider-token") {
                    assert!(
                        result.unwrap().configs().configurations()[0].attributes()["api_token"]
                            .secret_payload()
                            .is_some()
                    );
                } else if optional {
                    assert!(
                        !result.unwrap().configs().configurations()[0]
                            .attributes()
                            .contains_key("api_token")
                    );
                } else {
                    let error = match result {
                        Ok(_) => panic!("missing required defaults must fail"),
                        Err(error) => error,
                    };
                    assert_eq!(
                        error.to_string(),
                        "provider acme: secret attribute api_token is required; set one of ACME_TOKEN, ACME_TOKEN_FALLBACK, or write api_token = env(\"NAME\") in the provider block"
                    );
                }
            }
        }
    }

    #[test]
    fn state_bucket_delete_retains_empty_identity_diagnostic() {
        let result = state_bucket_delete_permit(
            &SchemaRegistry::new(),
            &bucket_delete_configuration(""),
            "mock",
            "test.Bucket",
        );
        let Err(error) = result else {
            panic!("an empty bucket must be rejected");
        };
        assert_eq!(
            error.to_string(),
            "State bucket name '' is not a valid resource identity: resource identity cannot be empty"
        );
        assert!(matches!(error, AppError::InvalidStateBucketIdentity {
            bucket_name, error: carina_core::resource::ResourceIdentityError::Empty,
        } if bucket_name.is_empty()));
    }

    #[test]
    fn state_bucket_delete_retains_nonempty_invalid_identity_diagnostic() {
        // Empty is currently the only ResourceIdentityError. Exercise error
        // translation directly so a rejected nonempty name retains its context
        // without adding a new identity restriction just for this test.
        let error = state_bucket_delete_error(
            &bucket_delete_configuration("configured-bucket"),
            carina_core::resolved_graph::BackendResourceError::Identity(
                carina_core::resource::ResourceIdentityError::Empty,
            )
            .into(),
        );
        assert_eq!(
            error.to_string(),
            "State bucket name 'configured-bucket' is not a valid resource identity: resource identity cannot be empty"
        );
        assert!(
            matches!(error, AppError::InvalidStateBucketIdentity { bucket_name, .. }
            if bucket_name == "configured-bucket")
        );
    }

    #[test]
    fn state_bucket_delete_retains_provider_identifier_diagnostic() {
        let error = state_bucket_delete_error(
            &bucket_delete_configuration("configured-bucket"),
            carina_core::resolved_graph::BackendResourceError::Identifier(
                AppliedIdentifier::new("").unwrap_err(),
            )
            .into(),
        );
        assert!(
            matches!(error, AppError::InvalidStateBucketProviderIdentifier { bucket_name, .. }
            if bucket_name == "configured-bucket")
        );
    }

    fn bucket_delete_configuration(name: &str) -> carina_core::parser::ExpandedInferredFile {
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.backend = Some(carina_core::parser::ExpandedBackendConfig {
            backend_type: "s3".into(),
            attributes: (HashMap::<String, _>::from([(
                "bucket".into(),
                Value::Concrete(ConcreteValue::String(name.into())),
            )]))
            .try_into()
            .unwrap(),
            attribute_spans: Default::default(),
        });
        parsed
    }

    #[derive(Default)]
    struct BucketDeleteRecorder {
        request: std::sync::Mutex<Option<carina_core::provider::DeleteRequest>>,
    }
    impl Provider for BucketDeleteRecorder {
        fn name(&self) -> &str {
            "bucket-delete-recorder"
        }
        fn read(
            &self,
            _: &ResourceId,
            _: &AppliedIdentifier,
            _: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ReadOutcome>> {
            unreachable!()
        }
        fn read_data_source(
            &self,
            _: &carina_core::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<State>> {
            unreachable!()
        }
        fn create(
            &self,
            _: &ResourceId,
            _: CreateRequest,
            _: carina_core::provider::CreateAttempt,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
        > {
            unreachable!()
        }
        fn resume_create(
            &self,
            _: carina_core::provider::ResumeCreateRequest,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
        > {
            unreachable!()
        }
        fn update(
            &self,
            _: &ResourceId,
            _: &AppliedIdentifier,
            _: UpdateRequest,
            _: carina_core::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
            unreachable!()
        }
        fn required_permissions(
            &self,
            _: &ResourceId,
            _: carina_core::effect::PlanOp,
        ) -> ProviderResult<Vec<String>> {
            Ok(Vec::new())
        }
        fn delete(
            &self,
            attempt: carina_core::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            assert_eq!(attempt.id().identity_str(), Some("state"));
            assert_eq!(attempt.identifier().as_str(), "state");
            *self.request.lock().unwrap() = Some(attempt.request().clone());
            Box::pin(async move {
                drop(attempt);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn state_bucket_delete_request_resolves_the_bucket_schema() {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "aws",
            ResourceSchema::new("s3.Bucket")
                .default_prevent_destroy()
                .validate()
                .expect("bucket schema must validate"),
        );

        let provider = std::sync::Arc::new(BucketDeleteRecorder::default());
        let permit = state_bucket_delete_permit(
            &schemas,
            &bucket_delete_configuration("state"),
            "aws",
            "s3.Bucket",
        )
        .expect("the registered bucket schema must resolve");
        carina_core::executor::dispatch_delete(
            &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
            permit,
            &schemas,
        )
        .await
        .unwrap();
        let request = provider
            .request
            .lock()
            .unwrap()
            .take()
            .expect("provider received delete");

        assert!(request.directives().prevent_destroy());
    }

    #[tokio::test]
    async fn state_bucket_delete_request_asks_provider_to_empty_the_bucket() {
        let mut schemas = SchemaRegistry::new();
        schemas.insert("aws", ResourceSchema::new("s3.Bucket").validate().unwrap());

        let provider = std::sync::Arc::new(BucketDeleteRecorder::default());
        let permit = state_bucket_delete_permit(
            &schemas,
            &bucket_delete_configuration("state"),
            "aws",
            "s3.Bucket",
        )
        .expect("the registered bucket schema must resolve");
        carina_core::executor::dispatch_delete(
            &crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider))),
            permit,
            &schemas,
        )
        .await
        .unwrap();
        let request = provider
            .request
            .lock()
            .unwrap()
            .take()
            .expect("provider received delete");

        assert!(request.directives().force_delete());
    }

    #[tokio::test]
    async fn state_bucket_delete_dispatches_with_scheduler_permit() {
        use carina_provider_mock::{
            ConfiguredBuiltinMock, MockBehavior, MockObservations, MockScope,
        };

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("deletes.log");
        let provider = ConfiguredBuiltinMock::new(
            MockBehavior {
                observations: MockObservations {
                    delete_log: Some(log.clone()),
                    ..Default::default()
                },
                ..Default::default()
            },
            MockScope::memory(),
        )
        .create_provider();
        let mut schemas = SchemaRegistry::new();
        schemas.insert("mock", ResourceSchema::new("s3.Bucket").validate().unwrap());
        let permit = state_bucket_delete_permit(
            &schemas,
            &bucket_delete_configuration("state"),
            "mock",
            "s3.Bucket",
        )
        .unwrap();
        carina_core::executor::dispatch_delete(
            &crate::provider_text_fixtures::boundary(Box::new(provider)),
            permit,
            &schemas,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(log).unwrap(), "s3.Bucket.state\n");
    }

    #[tokio::test]
    async fn state_bucket_delete_reports_provider_attribute_for_missing_upstream_state() {
        let (_temp, downstream, parsed) = provider_upstream_fixture();
        std::fs::remove_file(
            downstream
                .parent()
                .unwrap()
                .join("upstream")
                .join(carina_state::LocalBackend::DEFAULT_STATE_FILE),
        )
        .unwrap();
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
        );

        let error = match load_state_bucket_delete_provider_inputs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(&downstream).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        {
            Ok(_) => panic!("bucket delete must fail when provider-referenced state is missing"),
            Err(error) => error,
        };
        let message = error.to_string();
        assert!(message.contains("upstream_state 'mgmt'"), "{message}");
        assert!(message.contains("no state found"), "{message}");
        assert!(
            message.contains("required by provider 'test' attribute 'role_arn'"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn state_bucket_delete_ignores_upstream_referenced_only_by_default_tags() {
        let (_temp, base_dir, _) = provider_default_tags_missing_upstream_fixture();
        let parsed = crate::test_support::inferred_fixture(
            "provider test { default_tags = { Owner = mgmt.owner } }\nlet mgmt = upstream_state { source = 'missing-upstream' }\n",
        );
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
        );
        let inputs = load_state_bucket_delete_provider_inputs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(&base_dir).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .expect("bucket delete must not load tag-only upstream state");
        let received_role_arn = Arc::new(Mutex::new(None));
        let ctx = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            (),
            vec![Box::new(ProviderConfigCaptureFactory {
                received_role_arn: Arc::clone(&received_role_arn),
            })],
            &parsed.providers,
        );

        create_state_bucket_delete_provider(
            &ctx,
            inputs.configs(),
            "test",
            &provider_mod::ProviderPlan::state_only(),
        )
        .await
        .expect("bucket delete must construct without resolving default tags");
        assert_eq!(*received_role_arn.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn state_bucket_delete_accepts_parser_deferred_non_literal_default_tags() {
        let temp = tempfile::tempdir().unwrap();
        let module_dir = temp.path().join("modules/standard-tags");
        std::fs::create_dir_all(&module_dir).unwrap();
        std::fs::write(
            module_dir.join("main.crn"),
            r#"
                arguments { environment: String }
                attributes { tags: map(String) = { Environment = environment } }
            "#,
        )
        .unwrap();
        let parsed = parse_file(
            r#"
                let tags_mod = use { source = "./modules/standard-tags" }
                let tags = tags_mod { environment = "dev" }

                provider test {
                    default_tags = tags.tags
                }
            "#,
            std::path::Path::new("state_bucket_delete.crn"),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("fixture must parse");
        assert!(
            parsed.providers[0]
                .unresolved_attributes
                .contains_key("default_tags"),
            "the fixture must exercise the parser shape used by bucket delete"
        );
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
        );

        let inputs = load_state_bucket_delete_provider_inputs(
            &crate::test_support::TestCommandRuntime::new(),
            &parsed,
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
            &crate::wiring::RuntimeCredentialCatalog::from_consented([]),
        )
        .await
        .expect("deferred default tags must not block bucket provider construction");
        let received_role_arn = Arc::new(Mutex::new(None));
        let ctx = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            (),
            vec![Box::new(ProviderConfigCaptureFactory {
                received_role_arn: Arc::clone(&received_role_arn),
            })],
            &parsed.providers,
        );

        create_state_bucket_delete_provider(
            &ctx,
            inputs.configs(),
            "test",
            &provider_mod::ProviderPlan::state_only(),
        )
        .await
        .expect("bucket delete must use the real prepared-provider path");
        assert_eq!(*received_role_arn.lock().unwrap(), None);
    }

    struct ModuleConstraintRefreshFactory {
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct ModuleConstraintRefreshProvider {
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct CancellingDataSourceRefreshFactory {
        reads: Arc<std::sync::atomic::AtomicUsize>,
        trigger: carina_core::shutdown::GracefulShutdownTrigger,
    }

    struct CancellingDataSourceRefreshProvider {
        reads: Arc<std::sync::atomic::AtomicUsize>,
        trigger: carina_core::shutdown::GracefulShutdownTrigger,
    }

    impl carina_core::provider::ProviderFactory for ModuleConstraintRefreshFactory {
        fn name(&self) -> &str {
            "test"
        }

        fn display_name(&self) -> &str {
            "state refresh module constraint provider"
        }

        fn validate_config(
            &self,
            _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
            _session: &carina_core::provider::ProviderValidationInputs,
        ) -> carina_core::provider::ProviderResult<()> {
            Ok(())
        }

        fn create_provider(
            &self,
            _config: &carina_core::provider::ProviderSession,
            _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ProviderInitialization>> {
            let reads = self.reads.clone();
            Box::pin(async move {
                Ok(carina_core::provider::InitializeOutcome::unavailable()
                    .with_provider(Box::new(ModuleConstraintRefreshProvider { reads })))
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            let schema_drafts: Vec<carina_core::schema::ResourceSchema> = vec![
                ResourceSchema::new("test.resource"),
                ResourceSchema::new("orphan"),
                ResourceSchema::new("lookup").as_data_source().attribute(
                    carina_core::schema::AttributeSchema::optional(
                        "query",
                        carina_core::schema::AttributeType::string(),
                    )
                    .build(),
                ),
            ];
            schema_drafts
                .into_iter()
                .map(|schema| {
                    schema
                        .validate()
                        .expect("factory test schema must be valid")
                })
                .collect()
        }
    }

    impl Provider for ModuleConstraintRefreshProvider {
        fn name(&self) -> &str {
            "state-refresh-module-constraint"
        }

        fn read(
            &self,
            id: &ResourceId,
            _identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ReadOutcome>> {
            let id = id.clone();
            Box::pin(async move { Ok(carina_core::provider::ReadOutcome::not_found(id)) })
        }

        fn read_data_source(
            &self,
            resource: &carina_core::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<State>> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let id = resource.id.clone();
            Box::pin(async move {
                Ok(State::<carina_core::resource::NoPlaceholder>::existing(
                    id,
                    HashMap::new(),
                ))
            })
        }

        fn create(
            &self,
            _id: &ResourceId,
            _request: CreateRequest,
            attempt: carina_core::provider::CreateAttempt,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
        > {
            Box::pin(async move {
                Err(attempt.not_created(ProviderError::internal("unexpected create")))
            })
        }

        fn resume_create(
            &self,
            _request: carina_core::provider::ResumeCreateRequest,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
        > {
            Box::pin(async { panic!("unexpected resume_create") })
        }

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &carina_core::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: carina_core::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
            Box::pin(async { Err(ProviderError::internal("unexpected update")) })
        }

        fn delete(
            &self,
            _attempt: carina_core::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async { Err(ProviderError::internal("unexpected delete")) })
        }

        fn required_permissions(
            &self,
            _id: &ResourceId,
            _op: carina_core::effect::PlanOp,
        ) -> ProviderResult<Vec<String>> {
            Ok(Vec::new())
        }
    }

    impl carina_core::provider::ProviderFactory for CancellingDataSourceRefreshFactory {
        fn name(&self) -> &str {
            "test"
        }

        fn display_name(&self) -> &str {
            "cancelling state refresh provider"
        }

        fn validate_config(
            &self,
            _attributes: &carina_core::provider::CanonicalProviderConfigAttributes,
            _session: &carina_core::provider::ProviderValidationInputs,
        ) -> carina_core::provider::ProviderResult<()> {
            Ok(())
        }

        fn create_provider(
            &self,
            _config: &carina_core::provider::ProviderSession,
            _initialize_outcome: carina_core::provider::InitializeOutcomeMint,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ProviderInitialization>> {
            let reads = self.reads.clone();
            let trigger = self.trigger.clone();
            Box::pin(async move {
                Ok(
                    carina_core::provider::InitializeOutcome::unavailable().with_provider(
                        Box::new(CancellingDataSourceRefreshProvider { reads, trigger }),
                    ),
                )
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            let schema_drafts: Vec<carina_core::schema::ResourceSchema> = vec![
                ResourceSchema::new("test.resource"),
                ResourceSchema::new("lookup").as_data_source().attribute(
                    carina_core::schema::AttributeSchema::optional(
                        "query",
                        carina_core::schema::AttributeType::string(),
                    )
                    .build(),
                ),
            ];
            schema_drafts
                .into_iter()
                .map(|schema| {
                    schema
                        .validate()
                        .expect("factory test schema must be valid")
                })
                .collect()
        }
    }

    impl Provider for CancellingDataSourceRefreshProvider {
        fn name(&self) -> &str {
            "cancelling-state-refresh"
        }

        fn read(
            &self,
            id: &ResourceId,
            _identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ReadOutcome>> {
            let id = id.clone();
            Box::pin(async move { Ok(carina_core::provider::ReadOutcome::not_found(id)) })
        }

        fn read_data_source(
            &self,
            resource: &carina_core::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<State>> {
            let call = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                self.trigger.request_graceful_shutdown();
            }
            let id = resource.id.clone();
            Box::pin(async move {
                Ok(State::<carina_core::resource::NoPlaceholder>::existing(
                    id,
                    HashMap::new(),
                ))
            })
        }

        fn create(
            &self,
            _id: &ResourceId,
            _request: CreateRequest,
            attempt: carina_core::provider::CreateAttempt,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
        > {
            Box::pin(async move {
                Err(attempt.not_created(ProviderError::internal("unexpected create")))
            })
        }

        fn resume_create(
            &self,
            _request: carina_core::provider::ResumeCreateRequest,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
        > {
            Box::pin(async { panic!("unexpected resume_create") })
        }

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &carina_core::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: carina_core::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
            Box::pin(async { Err(ProviderError::internal("unexpected update")) })
        }

        fn delete(
            &self,
            _attempt: carina_core::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async { Err(ProviderError::internal("unexpected delete")) })
        }

        fn required_permissions(
            &self,
            _id: &ResourceId,
            _op: carina_core::effect::PlanOp,
        ) -> ProviderResult<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn state_refresh_stops_dispatching_data_sources_after_cancellation() {
        let provider_config = carina_core::parser::ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(provider_config);
        parsed
            .data_sources
            .push(DataSource::with_provider("test", "lookup", "first", None));
        parsed
            .data_sources
            .push(DataSource::with_provider("test", "lookup", "second", None));
        let parsed = resolve_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        );
        let backend = non_empty_refresh_backend("test");
        let root = ShutdownToken::running();
        let (trigger, cancel) = root.with_graceful_shutdown_trigger();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider_configs = parsed.providers.clone();
        let validated_config = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(CancellingDataSourceRefreshFactory {
                reads: reads.clone(),
                trigger,
            })],
            &provider_configs,
        );
        let temp = tempfile::tempdir().unwrap();

        let error = run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            cancel,
        )
        .await
        .expect_err("graceful cancellation must interrupt state refresh");

        assert!(matches!(error, AppError::Interrupted), "{error:?}");
        assert_eq!(
            reads.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no data-source read may be dispatched after cancellation"
        );
    }

    #[tokio::test]
    async fn state_refresh_ignores_module_constraint_unrelated_to_data_source() {
        let composition = LiveComposition {
            id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", "checked",
            )),
            signature: LiveCompositionSignature {
                arguments: IndexMap::from([(
                    "value".to_string(),
                    saved_composition_argument(Value::Concrete(ConcreteValue::String(
                        "bad".into(),
                    ))),
                )]),
                attributes: IndexMap::new(),
                pending_constraints: vec![PendingModuleConstraint::argument_validation(
                    "value",
                    0,
                    ValidateExpr::Compare {
                        lhs: Box::new(ValidateExpr::Var("value".to_string())),
                        op: CompareOp::Ne,
                        rhs: Box::new(ValidateExpr::String(
                            serde_json::from_value(serde_json::json!("'bad'")).unwrap(),
                        )),
                    },
                    "value must not be bad".to_string(),
                )],
            },
            binding: Some(absolute_binding("checked")),
            dependency_bindings: Default::default(),
            module_name: "checked_module".to_string(),
            instance: "root.checked".to_string(),
            call_path: crate::test_composition_call_path(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        };
        let data_source = <DataSource>::with_provider("test", "lookup", "unrelated", None)
            .with_attribute(
                "query",
                Value::Concrete(ConcreteValue::String("literal".into())),
            );
        let provider_config = carina_core::parser::ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        };
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(provider_config);
        parsed.compositions.push(composition);
        parsed.data_sources.push(data_source);
        let parsed = resolve_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        );

        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("orphan", "old", "test", "old-id")
                    .expect("fixture identifier is non-empty"),
            )
            .unwrap();
        let backend = ModuleConstraintRefreshBackend { state };
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider_configs = parsed.providers.clone();
        let validated_config = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(ModuleConstraintRefreshFactory {
                reads: reads.clone(),
            })],
            &provider_configs,
        );
        let temp = tempfile::tempdir().unwrap();

        run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        .expect("an unrelated module constraint must not block a data-source read");

        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn state_refresh_ignores_module_constraint_when_there_are_no_data_sources() {
        let composition = LiveComposition {
            id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
                "_virtual", "checked",
            )),
            signature: LiveCompositionSignature {
                arguments: IndexMap::from([(
                    "value".to_string(),
                    saved_composition_argument(Value::Concrete(ConcreteValue::String(
                        "bad".into(),
                    ))),
                )]),
                attributes: IndexMap::new(),
                pending_constraints: vec![PendingModuleConstraint::argument_validation(
                    "value",
                    0,
                    ValidateExpr::Compare {
                        lhs: Box::new(ValidateExpr::Var("value".to_string())),
                        op: CompareOp::Ne,
                        rhs: Box::new(ValidateExpr::String(
                            serde_json::from_value(serde_json::json!("'bad'")).unwrap(),
                        )),
                    },
                    "value must not be bad".to_string(),
                )],
            },
            binding: Some(absolute_binding("checked")),
            dependency_bindings: Default::default(),
            module_name: "checked_module".to_string(),
            instance: "root.checked".to_string(),
            call_path: crate::test_composition_call_path(),
            quoted_string_attrs: HashSet::new(),
            declaration: Default::default(),
        };
        let mut parsed = carina_core::parser::ExpandedInferredFile::default();
        parsed.providers.push(carina_core::parser::ProviderConfig {
            name: "test".to_string(),
            attributes: Default::default(),
            default_tags: Default::default(),
            source: None,
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });
        parsed.compositions.push(composition);
        let parsed = resolve_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        );

        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("orphan", "old", "test", "old-id")
                    .expect("fixture identifier is non-empty"),
            )
            .unwrap();
        let backend = ModuleConstraintRefreshBackend { state };
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider_configs = parsed.providers.clone();
        let validated_config = ValidatedConfig::from_factories_for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            vec![Box::new(ModuleConstraintRefreshFactory { reads })],
            &provider_configs,
        );
        let temp = tempfile::tempdir().unwrap();

        run_state_refresh_locked(
            validated_config,
            &backend,
            StateLock::disabled_for_test().as_ref(),
            &carina_core::paths::ResolvedPath::new(temp.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            ShutdownToken::running(),
        )
        .await
        .expect("an unrelated module constraint cannot block an absent data-source phase");
    }

    fn fixed_lock_info() -> LockInfo {
        LockInfo::for_test_from_json(
            r#"{
                "id": "lock-123",
                "who": "another process",
                "operation": "apply",
                "created": "2026-11-15T17:12:03.123456+09:00",
                "expires": "2026-11-15T18:12:03.987654+09:00"
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn map_lock_error_explains_interrupted_run_with_utc_times() {
        let lock = fixed_lock_info();
        let error = map_lock_error(BackendError::locked(&lock), Path::new("."));

        assert_eq!(
            error.to_string(),
            "State is locked by another process (lock ID: lock-123, operation: apply, last updated 2026-11-15T08:12:03Z, expires 2026-11-15T09:12:04Z).\n\
             A previous run may have been stopped before it released the lock (for example, a CI job cancelled during cleanup); if so, the lock expires on its own at 2026-11-15T09:12:04Z.\n\
             If no other run is using this state, run: `carina force-unlock lock-123`"
        );
    }

    #[test]
    fn map_lock_error_includes_non_default_project_dir_in_force_unlock_hint() {
        let lock = fixed_lock_info();
        let error = map_lock_error(BackendError::locked(&lock), Path::new("infra/foo"));

        assert_eq!(
            error.to_string(),
            "State is locked by another process (lock ID: lock-123, operation: apply, last updated 2026-11-15T08:12:03Z, expires 2026-11-15T09:12:04Z).\n\
             A previous run may have been stopped before it released the lock (for example, a CI job cancelled during cleanup); if so, the lock expires on its own at 2026-11-15T09:12:04Z.\n\
             If no other run is using this state, run: `carina force-unlock lock-123 infra/foo`"
        );
    }

    fn outcome_unknown_state_fixture() -> StateFile {
        carina_state::load_state(
            &serde_json::json!({
                "version": StateFile::CURRENT_VERSION,
                "exports_version": carina_state::PublishedExports::CURRENT_VERSION,
                "serial": 4,
                "lineage": "state-forget-test",
                "carina_version": "test",
                "resources": [{
                    "resource_type": "test.Resource",
                    "identity": "unknown",
                    "provider": "mock",
                    "current": {
                        "kind": "create_outcome_unknown",
                        "started_at": "2026-10-30T03:00:00Z"
                    }
                }],
                "exports": {}
            })
            .to_string(),
        )
        .expect("outcome-unknown fixture must decode")
    }

    fn outcome_unknown_state_with_deposed_fixture() -> StateFile {
        carina_state::load_state(
            &serde_json::json!({
                "version": StateFile::CURRENT_VERSION,
                "exports_version": carina_state::PublishedExports::CURRENT_VERSION,
                "serial": 4,
                "lineage": "state-forget-deposed-test",
                "carina_version": "test",
                "resources": [{
                    "resource_type": "test.Resource",
                    "identity": "unknown",
                    "provider": "mock",
                    "current": {
                        "kind": "create_outcome_unknown",
                        "started_at": "2026-10-30T03:00:00Z"
                    },
                    "deposed": [{
                        "key": "00000000-0000-4000-8000-000000000001",
                        "identifier": "old-id",
                        "attributes": {},
                        "dependency_bindings": []
                    }]
                }],
                "exports": {}
            })
            .to_string(),
        )
        .expect("outcome-unknown fixture with deposed generation must decode")
    }

    #[test]
    fn state_forget_prompt_lists_deposed_generations_that_remain_tracked() {
        let mut state = outcome_unknown_state_with_deposed_fixture();
        let address = StateBlockAddress::new("mock", "test.Resource", "unknown");
        let row = state
            .find_outcome_unknown(&address)
            .expect("the fixture must select its outcome-unknown row");

        let prompt = format_state_forget_target(&address, row.resource());

        assert!(prompt.contains("Deposed generations that will remain tracked"));
        assert!(prompt.contains("identifier `old-id`"));
        assert!(prompt.contains("generation `00000000-0000-4000-8000-000000000001`"));
    }

    fn state_forget_fixture(state: &StateFile) -> CancellationFixtureBase {
        let fixture = CancellationFixtureBase::new();
        fixture.write_crn(format!(
            "backend local {{ path = \"{}\" }}\n",
            fixture.state_path().display()
        ));
        fixture.write_backend_lock();
        fixture.write_state(state);
        fixture
    }

    #[tokio::test]
    async fn state_forget_removes_and_persists_only_outcome_unknown_row() {
        let fixture = state_forget_fixture(&outcome_unknown_state_fixture());

        run_state_forget(
            &crate::test_support::TestCommandRuntime::new(),
            "mock.test.Resource",
            "unknown",
            true,
            fixture.config_path(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            carina_core::shutdown::testing::shutdown_channel().1,
        )
        .await
        .expect("outcome-unknown row may be forgotten");

        let persisted = fixture.read_state().await;
        assert!(persisted.resources().is_empty());
        assert_eq!(persisted.serial, 5);
    }

    #[tokio::test]
    async fn state_forget_keeps_deposed_generation_and_next_plan_deletes_it() {
        let fixture = state_forget_fixture(&outcome_unknown_state_with_deposed_fixture());

        run_state_forget(
            &crate::test_support::TestCommandRuntime::new(),
            "mock.test.Resource",
            "unknown",
            true,
            fixture.config_path(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            carina_core::shutdown::testing::shutdown_channel().1,
        )
        .await
        .expect("the outcome-unknown current instance may be forgotten");

        let persisted = fixture.read_state().await;
        let row = persisted
            .resources()
            .first()
            .expect("the deposed-only shell must remain persisted");
        assert!(matches!(row.current(), carina_state::CurrentInstance::None));
        assert_eq!(row.deposed.len(), 1);

        let mut plan = Plan::new();
        crate::wiring::add_deposed_delete_effects(&mut plan, &Some(persisted), &[]);
        assert!(matches!(
            plan.effects(),
            [Effect::Delete {
                identifier,
                generation: carina_core::effect::EffectGeneration::Deposed(_),
                ..
            }] if identifier.as_str() == "old-id"
        ));
    }

    #[tokio::test]
    async fn state_forget_rejects_normal_row_with_typed_removed_guidance() {
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("test.Resource", "normal", "mock", "provider-id")
                    .expect("fixture identifier is non-empty"),
            )
            .expect("normal fixture row is valid");
        let fixture = state_forget_fixture(&state);

        let error = run_state_forget(
            &crate::test_support::TestCommandRuntime::new(),
            "mock.test.Resource",
            "normal",
            true,
            fixture.config_path(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            carina_core::shutdown::testing::shutdown_channel().1,
        )
        .await
        .expect_err("ordinary rows cannot be forgotten");

        assert!(matches!(&error, AppError::StateForget(_)));
        assert!(
            error
                .to_string()
                .contains("removed { from = mock.test.Resource 'normal' }")
        );
        assert_eq!(fixture.read_state().await.resources().len(), 1);
    }

    #[tokio::test]
    async fn state_forget_reports_lock_contention_like_other_locked_commands() {
        let fixture = state_forget_fixture(&outcome_unknown_state_fixture());
        let backend = fixture.backend_handle();
        let held = backend
            .acquire_lock("apply", carina_core::shutdown::testing::cleanup_section())
            .await
            .expect("hold fixture lock");

        let error = run_state_forget(
            &crate::test_support::TestCommandRuntime::new(),
            "mock.test.Resource",
            "unknown",
            true,
            fixture.config_path(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            carina_core::shutdown::testing::shutdown_channel().1,
        )
        .await
        .expect_err("held lock must reject state forget");

        assert!(matches!(error, AppError::Config(_)));
        assert!(error.to_string().contains("State is locked by"));
        assert!(error.to_string().contains("operation: apply"));
        assert_eq!(fixture.read_state().await.resources().len(), 1);
        backend
            .release_lock(&held)
            .await
            .expect("release fixture lock");
    }

    #[tokio::test]
    async fn state_forget_confirmation_requires_yes_and_auto_approve_skips_input() {
        let cancelled = confirm_state_forget(
            &crate::test_support::TestCommandRuntime::new(),
            tokio::io::BufReader::new("no\n".as_bytes()),
            ShutdownToken::running(),
            false,
        )
        .await
        .expect("confirmation input is readable");
        assert_eq!(cancelled, StateForgetConfirmation::Cancelled);

        let confirmed = confirm_state_forget(
            &crate::test_support::TestCommandRuntime::new(),
            tokio::io::BufReader::new(tokio::io::empty()),
            ShutdownToken::running(),
            true,
        )
        .await
        .expect("auto approve does not read input");
        assert_eq!(confirmed, StateForgetConfirmation::Confirmed);
    }

    #[derive(Default)]
    struct DeposedRefreshTestProvider {
        read_results: HashMap<(String, String), Result<State, String>>,
        hydrate_saved_attrs: bool,
        hydrated_saved_values: Mutex<Vec<SnapshotValue>>,
    }

    impl DeposedRefreshTestProvider {
        fn with_read_state(mut self, id: &ResourceId, identifier: &str, state: State) -> Self {
            self.read_results
                .insert((id.to_string(), identifier.to_string()), Ok(state));
            self
        }

        fn with_read_error(
            mut self,
            id: &ResourceId,
            identifier: &str,
            error: impl Into<String>,
        ) -> Self {
            self.read_results
                .insert((id.to_string(), identifier.to_string()), Err(error.into()));
            self
        }

        fn with_saved_attr_hydration(mut self) -> Self {
            self.hydrate_saved_attrs = true;
            self
        }
    }

    impl Provider for DeposedRefreshTestProvider {
        fn name(&self) -> &str {
            "deposed-refresh-test"
        }

        fn read(
            &self,
            id: &ResourceId,
            identifier: &AppliedIdentifier,
            _request: ReadRequest,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::ReadOutcome>> {
            let key = (id.to_string(), identifier.as_str().to_string());
            let result = self
                .read_results
                .get(&key)
                .cloned()
                .unwrap_or_else(|| panic!("missing deposed refresh result for {:?}", key));
            Box::pin(async move {
                result
                    .map(crate::fixture_read_outcome)
                    .map_err(ProviderError::internal)
            })
        }

        fn read_data_source(
            &self,
            _resource: &carina_core::provider::ProviderReadyDataSource,
        ) -> BoxFuture<'_, ProviderResult<State>> {
            Box::pin(async { Err(ProviderError::internal("unexpected read_data_source")) })
        }

        fn create(
            &self,
            _id: &ResourceId,
            _request: CreateRequest,
            attempt: carina_core::provider::CreateAttempt,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::CreateOutcome, carina_core::provider::CreateFailure>,
        > {
            Box::pin(async move {
                Err(attempt.not_created(ProviderError::internal("unexpected create")))
            })
        }

        fn resume_create(
            &self,
            _request: carina_core::provider::ResumeCreateRequest,
        ) -> BoxFuture<
            '_,
            Result<carina_core::provider::ResumeOutcome, carina_core::provider::ResumeFailure>,
        > {
            Box::pin(async { panic!("unexpected resume_create") })
        }

        fn update(
            &self,
            _id: &ResourceId,
            _identifier: &carina_core::provider::AppliedIdentifier,
            _request: UpdateRequest,
            _attempt: carina_core::provider::UpdateAttempt,
        ) -> BoxFuture<'_, ProviderResult<carina_core::provider::UpdateOutcome>> {
            Box::pin(async { Err(ProviderError::internal("unexpected update")) })
        }

        fn delete(
            &self,
            _attempt: carina_core::provider::DeleteAttempt,
        ) -> BoxFuture<'_, ProviderResult<()>> {
            Box::pin(async { Err(ProviderError::internal("unexpected delete")) })
        }

        fn required_permissions(
            &self,
            _id: &ResourceId,
            _op: carina_core::effect::PlanOp,
        ) -> ProviderResult<Vec<String>> {
            Ok(Vec::new())
        }
    }

    impl ProviderNormalizer for DeposedRefreshTestProvider {
        fn normalize_desired<'a>(
            &'a self,
            _resources: &'a mut [carina_core::resource::ProviderResource],
        ) -> BoxFuture<'a, ProviderResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn normalize_state<'a>(
            &'a self,
            _current_states: &'a mut carina_core::provider::StateTransformMap,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn hydrate_read_state<'a>(
            &'a self,
            current_states: &'a mut carina_core::provider::StateTransformMap,
            saved_attrs: &'a carina_core::provider::SavedAttrs,
        ) -> BoxFuture<'a, ProviderResult<()>> {
            Box::pin(async move {
                if !self.hydrate_saved_attrs {
                    return Ok(());
                }
                for (id, state) in current_states.iter_mut() {
                    let Some(saved) = saved_attrs.get(id) else {
                        continue;
                    };
                    for (key, value) in saved {
                        state
                            .attributes
                            .entry(key.clone())
                            .or_insert_with(|| value.clone());
                        self.hydrated_saved_values
                            .lock()
                            .expect("hydration probe lock")
                            .push(value.clone());
                    }
                }
                Ok(())
            })
        }
    }

    fn deposed_key(raw: &str) -> DeposedKey {
        serde_json::from_value(json!(raw)).expect("test deposed key should deserialize")
    }

    fn deposed_instance(
        key: DeposedKey,
        identifier: &str,
        provider_instance: Option<&str>,
        attributes: HashMap<String, serde_json::Value>,
    ) -> DeposedInstance {
        DeposedInstance::from_persisted_json(
            key,
            identifier.to_string(),
            provider_instance.map(str::to_string),
            attributes,
            Default::default(),
        )
    }

    fn string_value(raw: &str) -> Value {
        Value::Concrete(ConcreteValue::String(raw.to_string().into()))
    }

    fn encoded_persisted_attributes(attributes: &PersistedAttributes) -> serde_json::Value {
        serde_json::to_value(attributes).expect("persisted attributes should serialize")
    }

    #[tokio::test]
    async fn state_refresh_loads_providers_once() {
        let fixture = CancellationFixtureBase::new();
        let state_path = fixture.state_path().display();
        fixture.write_crn(format!(
            "backend local {{ path = \"{state_path}\" }}\nprovider mock {{}}\n"
        ));
        fixture.write_backend_lock();

        let loads_before = fixture.runtime().provider_load_count();
        run_state_refresh(
            fixture.runtime(),
            fixture.config_path(),
            false,
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            fixture.shutdown_token(),
        )
        .await
        .expect("empty state refresh must succeed");

        assert_eq!(
            fixture.runtime().provider_load_count() - loads_before,
            1,
            "validation and locked refresh must share one provider load"
        );
    }

    #[tokio::test]
    async fn state_refresh_cleanup_priority_abandons_in_flight_read_and_releases_lock() {
        let mut fixture = CancellationFixtureBase::new();
        let state_path = fixture.state_path().display();
        fixture.write_crn(format!(
            "backend local {{ path = \"{state_path}\" }}\n\
             provider mock {{}}\n\
             let managed = mock.test.resource {{ name = \"managed\" }}\n"
        ));
        fixture.write_backend_lock();

        let mut initial_state = StateFile::new();
        let mut managed = ResourceState::try_applied("test.resource", "managed", "mock", "mock-id")
            .expect("fixture identifier is non-empty");
        managed.binding = Some(absolute_binding("managed"));
        managed.set_persisted_attribute("name".to_string(), serde_json::json!("managed"));
        initial_state
            .upsert_resource(managed)
            .expect("test state setup must be valid");
        let initial_serial = initial_state.serial;
        fixture.write_state(&initial_state);

        let provider_state_path = fixture.readiness_path("mock-provider-state.json");
        let provider_state = serde_json::json!({
            "version": 3,
            "states": {"mock-id": serde_json::json!({ "name": "managed" })},
        });
        std::fs::write(
            &provider_state_path,
            carina_core::utils::pretty_with_newline(&provider_state)
                .expect("serialize mock provider state"),
        )
        .expect("write mock provider state");
        let read_ready_path = fixture.readiness_path("mock-read-ready");
        let read_outcome_path = fixture.readiness_path("mock-read-outcome");
        fixture.configure_mock(
            carina_provider_mock::MockBehavior {
                read_delay: Some(carina_provider_mock::SelectedDelay {
                    address: "test.resource.managed".to_string(),
                    duration: std::time::Duration::from_millis(60000),
                }),
                observations: carina_provider_mock::MockObservations {
                    read_ready: Some(std::path::PathBuf::from(&read_ready_path)),
                    read_outcome: Some(std::path::PathBuf::from(&read_outcome_path)),
                    ..carina_provider_mock::MockObservations::default()
                },
                ..carina_provider_mock::MockBehavior::default()
            },
            carina_provider_mock::MockScope::file(std::path::PathBuf::from(&provider_state_path))
                .unwrap(),
        );
        let drain_barrier =
            install_refresh_drain_barrier(fixture.runtime(), fixture.shutdown_token());

        let provider_context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let refresh = run_state_refresh(
            fixture.runtime(),
            fixture.config_path(),
            true,
            &provider_context,
            fixture.shutdown_token(),
        );
        tokio::pin!(refresh);
        tokio::select! {
            // wall-clock-ok: hang guard waiting for the mock provider read-readiness file on disk.
            ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !read_ready_path.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }) => ready.expect("mock provider did not signal that the blocked read started"),
            result = &mut refresh => {
                panic!("state refresh returned before the managed read blocked: {result:?}");
            }
        }
        assert!(fixture.lock_path().exists(), "fixture must hold the lock");
        fixture.shutdown_trigger().request_graceful_shutdown();
        tokio::select! {
            // wall-clock-ok: hang guard for the real provider refresh-drain handshake.
            reached = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                drain_barrier.reached(),
            ) => reached.expect("state refresh did not enter its in-flight drain wait"),
            result = &mut refresh => {
                panic!("state refresh returned before entering its in-flight drain wait: {result:?}");
            }
        }
        fixture.shutdown_trigger().prioritize_cleanup();
        drain_barrier.release();
        // wall-clock-ok: bounds cleanup-priority abandonment of a mock read held for 60s.
        let err = tokio::time::timeout(std::time::Duration::from_secs(1), refresh)
            .await
            .expect("cleanup priority must abandon the in-flight read")
            .unwrap_err();

        assert!(matches!(err, AppError::Interrupted));
        assert_eq!(
            std::fs::read_to_string(&read_outcome_path)
                .expect("mock provider must record the in-flight read outcome"),
            "abandoned\n",
            "the in-flight state refresh read must be dropped before producing a result"
        );
        let state = fixture.read_state().await;
        assert_eq!(
            state.serial, initial_serial,
            "abandoned refresh must not save"
        );
        assert!(
            state
                .find_resource("mock", "test.resource", "managed")
                .is_some(),
            "an abandoned refresh must preserve the persisted resource"
        );
        assert!(!fixture.lock_path().exists(), "lock must be released");
    }

    async fn assert_state_refresh_expansion_hydrates_lifted_saved_enum_attrs(
        color_mode: crate::output_style::ColorMode,
        loop_target: &str,
    ) {
        let source = r#"
                let source = aws.service.Source {
                    name = "source"
                }

                LOOP_TARGETfor (_, item) in source.items {
                    aws.service.Widget {
                        name = item
                    }
                }
            "#
        .replacen("LOOP_TARGET", loop_target, 1);
        let parsed = parse_file(
            &source,
            std::path::Path::new("state_refresh.crn"),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("test config should parse");
        assert_eq!(parsed.parsed_deferred_for_expressions().len(), 1);
        let parsed = resolve_authored_file_for_test(
            parsed,
            &carina_core::paths::ResolvedPath::new(Path::new(".")).unwrap(),
        );

        let sorted_resources = sort_resources_by_dependencies(&parsed.resources).unwrap();
        let source = parsed
            .resources
            .iter()
            .find(|resource| {
                resource.binding.as_ref().map(|binding| binding.as_str()) == Some("source")
            })
            .expect("source resource");
        let current_states = HashMap::from([(
            source.id.clone(),
            Current::from_state(
                State::<carina_core::resource::NoPlaceholder>::existing(
                    source.id.clone(),
                    HashMap::from([
                        ("name".to_string(), string_value("source")),
                        (
                            "items".to_string(),
                            Value::Concrete(ConcreteValue::List(vec![string_value("widget-1")])),
                        ),
                    ]),
                )
                .with_identifier("source-id"),
            ),
        )]);
        let widget_schema = ResourceSchema::new("service.Widget")
            .attribute(
                AttributeSchema::optional("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::optional(
                    "status",
                    AttributeType::enum_(
                        carina_core::schema::enum_identity("Status", Some("aws.service.Widget")),
                        Some(vec!["Enabled".to_string()]),
                        vec![("Enabled".to_string(), "enabled".to_string())],
                        None,
                        None,
                    ),
                )
                .build(),
            )
            .validate()
            .expect("schema fixture must be valid");
        let mut schemas = SchemaRegistry::new();
        schemas.insert("aws", widget_schema.clone());

        let source_schema = ResourceSchema::new("service.Source")
            .attribute(
                AttributeSchema::optional("name", AttributeType::string())
                    .create_only()
                    .build(),
            )
            .attribute(
                AttributeSchema::provider_populated(
                    "items",
                    AttributeType::list(AttributeType::string()),
                )
                .build(),
            )
            .validate()
            .expect("source schema fixture must be valid");
        schemas.insert("aws", source_schema.clone());

        let preview = crate::wiring::expand_same_config_deferred_for(
            &parsed,
            &sorted_resources,
            &current_states,
            &carina_core::data_source_value::DataSourceValues::empty(),
            &schemas,
            &carina_core::provider::RawSavedAttrs::default().lift(&schemas),
            &HashMap::new(),
            &std::collections::BTreeMap::new(),
            &[],
            &HashSet::new(),
            &HashSet::new(),
        )
        .expect("loop should expand");
        let child = preview
            .sorted_resources
            .iter()
            .find(|resource| resource.id.resource_type == "service.Widget")
            .expect("materialized child")
            .clone();
        assert_eq!(preview.new_child_ids, HashSet::from([child.id.clone()]));
        if loop_target.is_empty() {
            assert!(child.binding.is_none());
            assert!(child.loop_provenance.display_origin().is_some());
        } else {
            assert_eq!(
                child.binding.as_ref().map(|binding| binding.as_str()),
                Some("widgets[0]")
            );
        }

        let mut state_file = StateFile::new();
        let mut child_state = ResourceState::try_applied(
            &child.id.resource_type,
            child.id.identity().expect("resolved identity").clone(),
            &child.id.provider,
            "widget-1",
        )
        .expect("fixture identifier is non-empty")
        .with_attribute("status", json!("Enabled"));
        child_state.directives.provider_instance = child.id.provider_instance.clone();
        state_file
            .upsert_resource(child_state)
            .expect("test state setup must be valid");

        let desired_ids = sorted_resources
            .iter()
            .map(|resource| resource.id.clone())
            .collect();
        let refreshed = State::<carina_core::resource::NoPlaceholder>::existing(
            child.id.clone(),
            HashMap::new(),
        )
        .with_identifier("widget-1");
        let provider = DeposedRefreshTestProvider::default()
            .with_saved_attr_hydration()
            .with_read_state(&child.id, "widget-1", refreshed);
        let provider = std::sync::Arc::new(provider);
        let provider_boundary = crate::provider_text_fixtures::boundary_with_components(
            Box::new(std::sync::Arc::clone(&provider)),
            Box::new(std::sync::Arc::clone(&provider)),
            &schemas,
        );
        let (orphans, already_refreshed) = refresh_orphans_until_cancelled(
            &crate::test_support::TestCommandRuntime::new(),
            &provider_boundary,
            carina_state::PreparedRows::from_state(
                Some(&state_file),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable
            .build_orphans(&desired_ids),
            Some(&state_file),
            &schemas,
            &ShutdownToken::running(),
        )
        .await
        .expect("production orphan refresh should succeed");
        let orphans = orphans.into_plan_orphans();
        let state_file = Some(state_file);
        let expansion_prelude = crate::wiring::DeferredForExpansionPrelude::new_for_state_refresh(
            &parsed,
            &carina_state::ResolvedRemovedClaims::resolve(
                &parsed.state_blocks,
                state_file.as_ref(),
            ),
            &state_file,
            &schemas,
        )
        .expect("expansion prelude");
        let mut prepared_expansion = expansion_prelude
            .preserve_addresses(crate::wiring::PreserveDeferredForExpansionInputs {
                managed_current: current_states,
                orphans,
                already_refreshed,
            })
            .seal(carina_core::data_source_value::DataSourceValues::empty());
        let progress = ProgressBackend::plain(color_mode, std::io::sink());
        let refresh_phase = RefreshPhase::start(&progress);
        let mut validated_config = ValidatedConfig::from_factories_with_additional_schemas_for_test::<
            carina_core::resource::NoPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
        >(
            &crate::test_support::TestCommandRuntime::new(),
            parsed,
            Vec::new(),
            &[],
            [
                ("aws".to_string(), source_schema),
                ("aws".to_string(), widget_schema),
            ],
        );
        let (_comparison_schemas, comparison_provider) =
            carina_core::provider::comparison_fixture_for_test(
                &schemas,
                preview.sorted_resources.iter().map(|resource| &resource.id),
            );
        validated_config
            .expand_refresh_and_lift_states(crate::wiring::ValidatedExpandRefreshAndLiftInputs {
                provider: &provider_boundary,
                comparison_provider: &comparison_provider,
                expansion: &mut prepared_expansion,
                warning_policy: crate::wiring::DeferredForWarningPolicy::Suppress,
                remote_bindings: &crate::commands::plan::LoadedUpstreamBindings::for_test(
                    Default::default(),
                ),
                state_file: &state_file,
                saved_dep_bindings: &HashMap::new(),
                refresh_phase: &refresh_phase,
            })
            .await
            .expect("refresh expansion should succeed");
        let crate::wiring::PreparedDeferredForExpansionParts { addressed, .. } =
            prepared_expansion.into_parts();
        let crate::wiring::AddressedStateParts {
            managed_current: current_states,
            orphans,
            ..
        } = addressed.into_parts();
        assert!(
            !current_states.contains_key(&child.id),
            "expansion must not duplicate an orphan-owned child into current states"
        );
        assert!(orphans.contains_key(&child.id));

        let hydrated = provider
            .hydrated_saved_values
            .lock()
            .expect("hydration probe lock");
        assert!(
            matches!(
                hydrated.as_slice(),
                [Value::Concrete(ConcreteValue::CanonicalEnum(value))]
                    if value.api_value() == "Enabled"
            ),
            "saved enum must be lifted before hydration, got {hydrated:?}"
        );
    }

    #[tokio::test]
    async fn state_refresh_expansion_hydrates_lifted_saved_enum_attrs() {
        let color_mode = crate::output_style::ColorMode::Plain;
        assert_state_refresh_expansion_hydrates_lifted_saved_enum_attrs(
            color_mode,
            "let widgets = ",
        )
        .await;
    }

    #[tokio::test]
    async fn state_refresh_unbound_expansion_hydrates_lifted_saved_enum_attrs() {
        let color_mode = crate::output_style::ColorMode::Plain;
        assert_state_refresh_expansion_hydrates_lifted_saved_enum_attrs(color_mode, "").await;
    }

    fn deposed_format_state() -> StateFile {
        let mut state = StateFile::new();
        let mut row = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-new")
            .expect("fixture identifier is non-empty")
            .with_attribute("cidr_block", json!("10.0.0.0/16"))
            .with_attribute("vpc_id", json!("vpc-new"));
        row.binding = Some(absolute_binding("main"));
        row.deposed.push(deposed_instance(
            deposed_key("dep-a"),
            "vpc-old",
            None,
            HashMap::from([
                ("cidr_block".to_string(), json!("10.0.1.0/16")),
                ("vpc_id".to_string(), json!("vpc-old")),
            ]),
        ));
        row.deposed.push(deposed_instance(
            deposed_key("dep-b"),
            "vpc-older",
            None,
            HashMap::from([("vpc_id".to_string(), json!("vpc-older"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let mut shell = ResourceState::new("ec2.Subnet", "abandoned", "awscc");
        shell.deposed.push(deposed_instance(
            deposed_key("dep-shell"),
            "subnet-old",
            None,
            HashMap::from([("subnet_id".to_string(), json!("subnet-old"))]),
        ));
        state
            .upsert_resource(shell)
            .expect("test state setup must be valid");

        state
    }

    /// Load the fixture state file from `tests/fixtures/state_lookup/`.
    fn load_fixture_state() -> StateFile {
        load_fixture("state_lookup")
    }

    /// Load a named fixture state file from `tests/fixtures/<name>/`.
    fn load_fixture(name: &str) -> StateFile {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        let path = PathBuf::from(format!(
            "{}/tests/fixtures/{}/carina.state.json",
            manifest_dir, name
        ));
        let contents = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("Failed to read fixture {}: {}", path.display(), e));
        carina_state::load_state(&contents)
            .unwrap_or_else(|e| panic!("Failed to parse fixture {}: {}", path.display(), e))
    }

    // --- find_resource_by_query tests ---

    #[test]
    fn find_resource_by_binding() {
        let state = load_fixture_state();
        let found = find_resource_by_query(&state, "vpc").unwrap();
        assert_eq!(found.identity.as_str(), "my-vpc");
        assert_eq!(found.resource_type, "ec2.Vpc");
    }

    #[test]
    fn find_resource_by_name_fallback() {
        let state = load_fixture_state();
        // "main-rt" has no binding, so lookup by name should work
        let found = find_resource_by_query(&state, "main-rt").unwrap();
        assert_eq!(found.resource_type, "ec2.RouteTable");
    }

    #[test]
    fn find_resource_not_found() {
        let state = load_fixture_state();
        assert!(find_resource_by_query(&state, "nonexistent").is_none());
    }

    #[test]
    fn binding_takes_precedence_over_name() {
        let mut state = StateFile::new();
        let mut rs1 = ResourceState::new("ec2.Vpc", "vpc", "awscc");
        rs1.binding = Some(absolute_binding("my_vpc"));
        let mut rs2 = ResourceState::new("ec2.Subnet", "my_vpc", "awscc");
        rs2.binding = None;
        state
            .upsert_resource(rs1)
            .expect("test state setup must be valid");
        state
            .upsert_resource(rs2)
            .expect("test state setup must be valid");

        let found = find_resource_by_query(&state, "my_vpc").unwrap();
        // Should find the one with binding="my_vpc", not name="my_vpc"
        assert_eq!(found.resource_type, "ec2.Vpc");
    }

    // --- format_state_list fixture tests ---

    #[test]
    fn state_list_shows_all_resources() {
        let state = load_fixture_state();
        let lines = format_state_list(&state);
        let output = lines.join("\n");
        insta::assert_snapshot!(output);
    }

    #[test]
    fn state_list_includes_deposed_entries_and_shell_rows() {
        let lines = format_state_list(&deposed_format_state());
        assert_eq!(
            lines,
            vec![
                "awscc.ec2.Vpc main",
                "awscc.ec2.Vpc main  (deposed dep-a vpc-old)",
                "awscc.ec2.Vpc main  (deposed dep-b vpc-older)",
                "awscc.ec2.Subnet abandoned  (no current instance)",
                "awscc.ec2.Subnet abandoned  (deposed dep-shell subnet-old)",
            ]
        );
    }

    #[test]
    fn state_list_distinguishes_malformed_current_instance_from_deposed_shell() {
        let mut state = StateFile::new();
        let malformed = ResourceState::new("ec2.Subnet", "malformed", "awscc")
            .with_attribute("subnet_id", json!("subnet-live"));
        state
            .upsert_resource(malformed)
            .expect("test state setup must be valid");

        assert_eq!(
            format_state_list(&state),
            vec!["awscc.ec2.Subnet malformed  (missing provider identifier)"]
        );
    }

    // --- format_state_lookup fixture tests ---

    #[test]
    fn lookup_full_resource_returns_json() {
        let state = load_fixture_state();
        let output = format_state_lookup(&state, "vpc", false).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_attribute_returns_raw_value() {
        let state = load_fixture_state();
        let output = format_state_lookup(&state, "vpc.vpc_id", false).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_attribute_json_returns_quoted_value() {
        let state = load_fixture_state();
        let output = format_state_lookup(&state, "vpc.vpc_id", true).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_boolean_attribute_raw() {
        let state = load_fixture_state();
        let output = format_state_lookup(&state, "vpc.enable_dns_support", false).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_boolean_attribute_json() {
        let state = load_fixture_state();
        let output = format_state_lookup(&state, "vpc.enable_dns_support", true).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_object_attribute() {
        let state = load_fixture_state();
        let output = format_state_lookup(&state, "subnet.tags", false).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_nonexistent_resource_returns_error() {
        let state = load_fixture_state();
        let err = format_state_lookup(&state, "nonexistent", false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Resource 'nonexistent' not found"),
            "unexpected error: {}",
            msg
        );
    }

    #[test]
    fn lookup_nonexistent_attribute_returns_error() {
        let state = load_fixture_state();
        let err = format_state_lookup(&state, "vpc.nonexistent_attr", false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("Attribute 'nonexistent_attr' not found"),
            "unexpected error: {}",
            msg
        );
    }

    #[test]
    fn lookup_resource_without_binding_by_name() {
        let state = load_fixture_state();
        // route_table has no binding, look up by name
        let output = format_state_lookup(&state, "main-rt", false).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_resource_without_binding_attribute() {
        let state = load_fixture_state();
        let output = format_state_lookup(&state, "main-rt.route_table_id", false).unwrap();
        insta::assert_snapshot!(output);
    }

    #[test]
    fn lookup_full_resource_includes_deposed_generations() {
        let output = format_state_lookup(&deposed_format_state(), "main", false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(parsed["current"]["identifier"], "vpc-new");
        assert_eq!(parsed["current"]["attributes"]["vpc_id"], "vpc-new");
        assert_eq!(parsed["deposed"][0]["key"], "dep-a");
        assert_eq!(parsed["deposed"][0]["identifier"], "vpc-old");
        assert_eq!(parsed["deposed"][0]["marker"], "(deposed dep-a vpc-old)");
        assert_eq!(parsed["deposed"][0]["attributes"]["vpc_id"], "vpc-old");
        assert_eq!(parsed["deposed"][1]["key"], "dep-b");
        assert_eq!(parsed["deposed"][1]["identifier"], "vpc-older");
    }

    #[test]
    fn lookup_attribute_ignores_deposed_generations() {
        let output = format_state_lookup(&deposed_format_state(), "main.vpc_id", false).unwrap();
        assert_eq!(output, "vpc-new");

        let output = format_state_lookup(&deposed_format_state(), "main.vpc_id", true).unwrap();
        assert_eq!(output, "\"vpc-new\"");
    }

    #[test]
    fn lookup_attribute_missing_on_current_errors_even_when_deposed_has_it() {
        let err = format_state_lookup(&deposed_format_state(), "abandoned.subnet_id", false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Attribute 'subnet_id' not found on resource 'abandoned'"),
            "unexpected error: {err}"
        );

        let err = format_state_lookup(&deposed_format_state(), "abandoned.subnet_id", true)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Attribute 'subnet_id' not found on resource 'abandoned'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn lookup_json_resource_matches_state_show_json_row_after_anonymous_resource() {
        let anonymous =
            ResourceState::try_applied("test.resource", "anonymous-first", "mock", "anonymous-id")
                .expect("fixture identifier must be non-empty")
                .with_attribute("name", json!("anonymous"));

        let mut target =
            ResourceState::try_applied("test.resource", "target-resource", "mock", "target-id")
                .expect("fixture identifier must be non-empty")
                .with_attribute("name", json!("target"));
        target.binding = Some(absolute_binding("target"));

        let trailing =
            ResourceState::try_applied("test.resource", "trailing-resource", "mock", "trailing-id")
                .expect("fixture identifier must be non-empty")
                .with_attribute("name", json!("trailing"));

        let mut state = StateFile::new();
        for row in [anonymous, target, trailing] {
            state
                .upsert_resource(row)
                .expect("test state setup must be valid");
        }
        assert!(state.resources()[0].binding.is_none());

        let document =
            StateShowDocument::from_state(&state).expect("state show JSON document must render");
        let shown_target = document
            .resources
            .iter()
            .find(|resource| resource.binding.as_deref() == Some("target"))
            .expect("target row must be present in state show JSON");
        let shown_target =
            serde_json::to_value(shown_target).expect("state show resource must serialize");

        let lookup_target = format_state_lookup(&state, "target", true)
            .expect("state lookup JSON must render the target");
        let lookup_target: serde_json::Value =
            serde_json::from_str(&lookup_target).expect("state lookup must emit valid JSON");

        assert_eq!(lookup_target, shown_target);
    }

    #[test]
    fn lookup_json_in_flight_resource_returns_public_row_and_rejects_attributes() {
        let id =
            ResourceId::with_provider_identity("mock", "test.resource", "pending-resource", None);
        let resource = resolved(Resource::from_id(id.clone()));
        let pending = crate::fixture_in_flight_create(
            &id,
            "resume-token",
            Some("pending-id"),
            Sent::AllRequestAttributes,
        );
        let mut row = ResourceState::from_in_flight(
            &resource,
            &pending,
            None,
            None,
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("in-flight fixture must be encodable");
        row.binding = Some(absolute_binding("pending"));
        let mut state = StateFile::new();
        state
            .upsert_resource(row)
            .expect("in-flight fixture must be valid");

        let output = format_state_lookup(&state, "pending", true).unwrap();
        let output: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["binding"], "pending");
        assert_eq!(output["current"]["kind"], "create_in_flight");
        assert_eq!(output["current"]["identifier"], "pending-id");
        assert_eq!(output["current"]["attributes"], json!({}));

        let error = format_state_lookup(&state, "pending.name", true)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "Cannot look up attribute 'name' on resource 'pending': create in flight since"
            ),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn lookup_shell_row_returns_deposed_generations() {
        let output = format_state_lookup(&deposed_format_state(), "abandoned", false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(parsed["current"].is_null());
        assert_eq!(parsed["deposed"][0]["key"], "dep-shell");
        assert_eq!(parsed["deposed"][0]["identifier"], "subnet-old");
        assert_eq!(
            parsed["deposed"][0]["marker"],
            "(deposed dep-shell subnet-old)"
        );
        assert_eq!(
            parsed["deposed"][0]["attributes"]["subnet_id"],
            "subnet-old"
        );
    }

    #[test]
    fn lookup_full_resource_current_keeps_attributes_without_identifier() {
        let mut state = StateFile::new();
        let mut row = ResourceState::new("ec2.Vpc", "main", "awscc")
            .with_attribute("vpc_id", json!("vpc-current"));
        row.binding = Some(absolute_binding("main"));
        row.deposed.push(deposed_instance(
            deposed_key("dep-a"),
            "vpc-old",
            None,
            HashMap::from([("vpc_id".to_string(), json!("vpc-old"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let output = format_state_lookup(&state, "main", false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(parsed["current"]["identifier"].is_null());
        assert_eq!(parsed["current"]["attributes"]["vpc_id"], "vpc-current");
    }

    // --- complete_state_lookup_from tests ---

    fn candidate_values(candidates: &[CompletionCandidate]) -> Vec<String> {
        let mut values: Vec<String> = candidates
            .iter()
            .map(|c| c.get_value().to_string_lossy().into_owned())
            .collect();
        values.sort();
        values
    }

    #[test]
    fn completion_future_state_version_is_rejected_without_candidates() {
        let found = StateFile::CURRENT_VERSION + 1;
        let contents = json!({
            "version": found,
            "serial": 0,
            "lineage": "future-completion-test",
            "carina_version": "future",
            "resources": []
        })
        .to_string();

        let result = parse_local_state_for_completion(&contents);
        assert!(
            matches!(
                result.as_ref(),
                Err(BackendError::StateVersionTooNew {
                    found: actual_found,
                    supported,
                }) if *actual_found == found && *supported == StateFile::CURRENT_VERSION
            ),
            "completion must preserve the typed future-version classification"
        );
    }

    #[test]
    fn completion_old_state_version_is_rejected_without_candidates() {
        const CHILD_ENV: &str = "CARINA_TEST_OLD_STATE_COMPLETION_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            assert!(complete_state_lookup(OsStr::new("")).is_empty());
            return;
        }

        let found = 20;
        let mut state = serde_json::to_value(load_fixture_state()).unwrap();
        state["version"] = json!(found);
        let contents = state.to_string();
        let result = parse_local_state_for_completion(&contents);
        assert!(
            matches!(
                result.as_ref(),
                Err(BackendError::StateVersionTooOld {
                    found: actual_found,
                    supported,
                }) if *actual_found == found && *supported == 21
            ),
            "completion must preserve the typed old-version classification"
        );

        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("carina.state.json"), contents).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::state::tests::completion_old_state_version_is_rejected_without_candidates",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .current_dir(directory.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(&format!("version {found}")),
            "{output:?}"
        );
    }

    #[test]
    fn completion_empty_input_returns_all_resource_names() {
        let state = load_fixture_state();
        let candidates = complete_state_lookup_from(&state, "");
        let values = candidate_values(&candidates);
        // vpc (binding), subnet (binding), main-rt (name, no binding)
        assert_eq!(values, vec!["main-rt", "subnet", "vpc"]);
    }

    #[test]
    fn completion_partial_resource_name() {
        let state = load_fixture_state();
        let candidates = complete_state_lookup_from(&state, "v");
        let values = candidate_values(&candidates);
        assert_eq!(values, vec!["vpc"]);
    }

    #[test]
    fn completion_no_match() {
        let state = load_fixture_state();
        let candidates = complete_state_lookup_from(&state, "nonexistent");
        assert!(candidates.is_empty());
    }

    #[test]
    fn completion_attribute_names_after_dot() {
        let state = load_fixture_state();
        let candidates = complete_state_lookup_from(&state, "vpc.");
        let values = candidate_values(&candidates);
        assert_eq!(
            values,
            vec!["vpc.cidr_block", "vpc.enable_dns_support", "vpc.vpc_id"]
        );
    }

    #[test]
    fn completion_attribute_partial_match() {
        let state = load_fixture_state();
        let candidates = complete_state_lookup_from(&state, "vpc.v");
        let values = candidate_values(&candidates);
        assert_eq!(values, vec!["vpc.vpc_id"]);
    }

    #[test]
    fn completion_attribute_unknown_resource() {
        let state = load_fixture_state();
        let candidates = complete_state_lookup_from(&state, "unknown.");
        assert!(candidates.is_empty());
    }

    #[test]
    fn completion_resource_without_binding_by_name() {
        let state = load_fixture_state();
        let candidates = complete_state_lookup_from(&state, "main-rt.");
        let values = candidate_values(&candidates);
        assert_eq!(values, vec!["main-rt.route_table_id", "main-rt.vpc_id"]);
    }

    #[test]
    fn completion_does_not_offer_deposed_only_attributes() {
        let candidates = complete_state_lookup_from(&deposed_format_state(), "abandoned.");
        assert!(candidates.is_empty());
    }

    // --- format_state_show tests ---

    #[test]
    fn state_show_displays_all_resources_with_attributes() {
        let state = load_fixture_state();
        let output = format_state_show(&state);
        insta::assert_snapshot!(output);
    }

    #[test]
    fn state_show_includes_deposed_generations_and_shell_rows() {
        let output = format_state_show(&deposed_format_state());
        assert_eq!(
            output,
            "# awscc.ec2.Vpc (main)\n  cidr_block = '10.0.0.0/16'\n  vpc_id = 'vpc-new'\n  (deposed dep-a vpc-old)\n    cidr_block = '10.0.1.0/16'\n    vpc_id = 'vpc-old'\n  (deposed dep-b vpc-older)\n    vpc_id = 'vpc-older'\n\n# awscc.ec2.Subnet (abandoned)\n  (deposed dep-shell subnet-old)\n    subnet_id = 'subnet-old'\n"
        );
    }

    #[test]
    fn state_refresh_summary_reports_deposed_generations_separately() {
        assert_eq!(
            format_state_refresh_summary(
                2,
                1,
                &DeposedRefreshSummary {
                    total_generations: 3,
                    removed_generations: 1,
                    updated_generations: 2,
                    failed_generations: 0,
                },
            ),
            "State refreshed: 2 resources updated, 1 resource unchanged, 3 deposed generations reconciled (1 removed, 2 updated, 0 unchanged)."
        );
        assert_eq!(
            format_state_refresh_summary(
                1,
                2,
                &DeposedRefreshSummary {
                    total_generations: 1,
                    removed_generations: 1,
                    updated_generations: 0,
                    failed_generations: 0,
                },
            ),
            "State refreshed: 1 resource updated, 2 resources unchanged, 1 deposed generation reconciled (1 removed, 0 updated, 0 unchanged)."
        );
        assert_eq!(
            format_state_refresh_summary(
                1,
                2,
                &DeposedRefreshSummary {
                    total_generations: 3,
                    removed_generations: 1,
                    updated_generations: 1,
                    failed_generations: 1,
                },
            ),
            "State refreshed: 1 resource updated, 2 resources unchanged, 2 deposed generations reconciled (1 removed, 1 updated, 0 unchanged), 1 failed."
        );
        assert_eq!(
            format_state_refresh_summary(
                0,
                1,
                &DeposedRefreshSummary {
                    total_generations: 2,
                    removed_generations: 0,
                    updated_generations: 0,
                    failed_generations: 0,
                },
            ),
            "State refreshed: 0 resources updated, 1 resource unchanged, 0 deposed generations reconciled (0 removed, 0 updated, 2 unchanged)."
        );
        assert_eq!(
            format_state_refresh_summary(1, 2, &DeposedRefreshSummary::default()),
            "State refreshed: 1 resource updated, 2 resources unchanged."
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generations_drops_gone_updates_alive_and_preserves_current() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let gone_key = deposed_key("gone-key");
        let alive_key = deposed_key("alive-key");
        let mut state = StateFile::new();
        let mut row = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-current")
            .expect("fixture identifier is non-empty")
            .with_attribute("vpc_id", json!("vpc-current"))
            .with_attribute("cidr_block", json!("10.0.0.0/16"));
        row.deposed.push(deposed_instance(
            gone_key.clone(),
            "vpc-gone",
            None,
            HashMap::from([("vpc_id".to_string(), json!("vpc-gone"))]),
        ));
        row.deposed.push(deposed_instance(
            alive_key.clone(),
            "vpc-alive",
            Some("west"),
            HashMap::from([("vpc_id".to_string(), json!("vpc-alive-old"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let gone_id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None);
        let alive_id = ResourceId::with_provider_identity(
            "awscc",
            "ec2.Vpc",
            "main",
            Some("west".to_string()),
        );
        let provider = DeposedRefreshTestProvider::default()
            .with_read_state(
                &gone_id,
                "vpc-gone",
                State::<carina_core::resource::NoPlaceholder>::not_found(gone_id.clone()),
            )
            .with_read_state(
                &alive_id,
                "vpc-alive",
                State::<carina_core::resource::NoPlaceholder>::existing(
                    alive_id.clone(),
                    HashMap::from([
                        ("vpc_id".to_string(), string_value("vpc-alive")),
                        ("cidr_block".to_string(), string_value("10.0.1.0/16")),
                    ]),
                )
                .with_identifier("vpc-alive"),
            );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
        let desired = Resource::with_provider("awscc", "ec2.Vpc", "main", None);

        let summary = refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[resolved(desired)],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let row = state.find_resource("awscc", "ec2.Vpc", "main").unwrap();
        assert_eq!(
            row.identifier().map(|value| value.as_str()),
            Some("vpc-current")
        );
        assert_eq!(
            row.persisted_attributes()
                .expect("row has applied attributes")
                .get("vpc_id"),
            carina_core::value::json_to_dsl_value(&json!("vpc-current"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].key, alive_key);
        assert_eq!(row.deposed[0].identifier, "vpc-alive");
        assert_eq!(row.deposed[0].provider_instance.as_deref(), Some("west"));
        assert_eq!(
            row.deposed[0].persisted_attributes().get("vpc_id"),
            carina_core::value::json_to_dsl_value(&json!("vpc-alive"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            row.deposed[0].persisted_attributes().get("cidr_block"),
            carina_core::value::json_to_dsl_value(&json!("10.0.1.0/16"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            summary,
            DeposedRefreshSummary {
                total_generations: 2,
                removed_generations: 1,
                updated_generations: 1,
                failed_generations: 0,
            }
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_removes_shell_row_when_gone() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let mut row = ResourceState::new("ec2.Vpc", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("gone-key"),
            "vpc-gone",
            None,
            HashMap::from([("vpc_id".to_string(), json!("vpc-gone"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None);
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &id,
            "vpc-gone",
            State::<carina_core::resource::NoPlaceholder>::not_found(id.clone()),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));

        let summary = refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        assert!(state.find_resource("awscc", "ec2.Vpc", "main").is_none());
        assert_eq!(
            summary,
            DeposedRefreshSummary {
                total_generations: 1,
                removed_generations: 1,
                updated_generations: 0,
                failed_generations: 0,
            }
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_carries_previous_write_only_value_when_read_omits_it() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let mut row = ResourceState::new("db.Instance", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("carry-key"),
            "db-old",
            None,
            HashMap::from([
                ("password".to_string(), json!("previous-password")),
                ("endpoint".to_string(), json!("old.example")),
            ]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &id,
            "db-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([("endpoint".to_string(), string_value("new.example"))]),
            )
            .with_identifier("db-old"),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None)
            .with_attribute("password", string_value("new-desired-password"));
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("db.Instance")
                .attribute(
                    AttributeSchema::optional("password", AttributeType::string())
                        .write_only()
                        .build(),
                )
                .attribute(AttributeSchema::optional("endpoint", AttributeType::string()).build()))
            .validate()
            .expect("schema fixture must be valid"),
        );

        refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[resolved(desired)],
            &schemas,
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let attributes = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        assert_eq!(
            attributes.get("password"),
            carina_core::value::json_to_dsl_value(&json!("previous-password"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            attributes.get("endpoint"),
            carina_core::value::json_to_dsl_value(&json!("new.example"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_ignores_provider_echo_for_write_only_value() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let mut row = ResourceState::new("db.Instance", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("carry-key"),
            "db-old",
            None,
            HashMap::from([("password".to_string(), json!("previous-password"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &id,
            "db-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([(
                    "password".to_string(),
                    string_value("provider-echo-password"),
                )]),
            )
            .with_identifier("db-old"),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None)
            .with_attribute("password", string_value("new-desired-password"));
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("db.Instance").attribute(
                AttributeSchema::optional("password", AttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[resolved(desired)],
            &schemas,
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let attributes = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        assert_eq!(
            attributes.get("password"),
            carina_core::value::json_to_dsl_value(&json!("previous-password"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_masks_plaintext_secret_from_provider_read() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let mut row = ResourceState::new("db.Instance", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("secret-key"),
            "db-old",
            None,
            HashMap::from([("password".to_string(), json!("old-hash"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &id,
            "db-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([("password".to_string(), string_value("plain-secret"))]),
            )
            .with_identifier("db-old"),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None).with_attribute(
            "password",
            Value::Deferred(DeferredValue::Secret(
                carina_core::resource::SecretPayload::from_observation(string_value(
                    "plain-secret",
                )),
            )),
        );

        refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[resolved(desired)],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let persisted = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes()
            .clone();
        let encoded = encoded_persisted_attributes(&persisted);
        let stored =
            structural_secret_digest(encoded.get("password").expect("password should be stored"));
        assert!(stored.starts_with("$argon2id$"), "got {stored}");
        assert!(!stored.contains("plain-secret"));
    }

    #[tokio::test]
    async fn refresh_deposed_generation_carries_schema_write_only_plaintext_without_desired_secret()
    {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let mut row = ResourceState::new("db.Instance", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("secret-key"),
            "db-old",
            None,
            HashMap::from([("password".to_string(), json!("old-hash"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &ResolvedResourceId::new(id.clone()),
            "db-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([
                    ("password".to_string(), string_value("plain-secret")),
                    ("endpoint".to_string(), string_value("db.example")),
                ]),
            )
            .with_identifier("db-old"),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("db.Instance")
                .attribute(
                    AttributeSchema::optional("password", AttributeType::string())
                        .write_only()
                        .build(),
                )
                .attribute(AttributeSchema::optional("endpoint", AttributeType::string()).build()))
            .validate()
            .expect("schema fixture must be valid"),
        );

        refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[],
            &schemas,
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let attributes = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        assert_eq!(
            attributes.get("endpoint"),
            carina_core::value::json_to_dsl_value(&json!("db.example"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            attributes.get("password"),
            carina_core::value::json_to_dsl_value(&json!("old-hash"))
                .unwrap()
                .map(|value| value.to_snapshot()),
            "deposed refresh must carry its persisted value instead of a provider echo"
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_rehashes_existing_hash_without_desired_secret() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let mut row = ResourceState::new("db.Instance", "main", "awscc");
        row.deposed.push(DeposedInstance::from_persisted_json(
            deposed_key("secret-key"),
            "db-old".to_string(),
            None,
            HashMap::from([(
                "password".to_string(),
                structural_legacy_secret(&"ab".repeat(32)),
            )]),
            Default::default(),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &ResolvedResourceId::new(id.clone()),
            "db-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([("password".to_string(), string_value("plain-secret"))]),
            )
            .with_identifier("db-old"),
        );

        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));

        let summary = refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let persisted = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        let encoded = encoded_persisted_attributes(persisted);
        let stored = structural_secret_digest(
            encoded
                .get("password")
                .expect("password should remain a stored secret hash"),
        );
        assert!(stored.starts_with("$argon2id$"), "got {stored}");
        assert!(!stored.contains("plain-secret"));
        assert_eq!(
            summary,
            DeposedRefreshSummary {
                total_generations: 1,
                removed_generations: 0,
                updated_generations: 1,
                failed_generations: 0,
            }
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_merges_nested_secret_hash_per_leaf_and_converges() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None);
        let previous_tags = json!({
            "Name": "old-name",
            "SecretTag": structural_legacy_secret(&"ab".repeat(32)),
        });
        let mut row = ResourceState::new("ec2.Vpc", "main", "awscc");
        row.deposed.push(DeposedInstance::from_persisted_json(
            deposed_key("nested-secret-key"),
            "vpc-old".to_string(),
            None,
            HashMap::from([("tags".to_string(), previous_tags.clone())]),
            Default::default(),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let mut provider_tags = indexmap::IndexMap::new();
        provider_tags.insert("Name".to_string(), string_value("new-name"));
        provider_tags.insert("SecretTag".to_string(), string_value("plain-secret"));
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &ResolvedResourceId::new(id.clone()),
            "vpc-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([(
                    "tags".to_string(),
                    Value::Concrete(ConcreteValue::Map(provider_tags)),
                )]),
            )
            .with_identifier("vpc-old"),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));

        refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let persisted = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        let encoded = encoded_persisted_attributes(persisted);
        let stored_tags = encoded.get("tags").expect("tags should be stored");
        assert_eq!(stored_tags["Name"], json!("new-name"));
        let secret = structural_secret_digest(&stored_tags["SecretTag"]);
        assert!(secret.starts_with("$argon2id$"), "got {secret}");
        assert!(!secret.contains("plain-secret"));

        refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();
        let persisted_again = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        let encoded_again = encoded_persisted_attributes(persisted_again);
        let stored_again = encoded_again
            .get("tags")
            .expect("tags should still be stored");
        assert_eq!(stored_again, stored_tags);
    }

    #[test]
    fn current_orphan_refresh_preserves_all_host_metadata_and_prevent_destroy() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_provider_identity(
            "awscc",
            "ec2.Subnet",
            "main",
            Some("west".to_string()),
        );
        let mut row = ResourceState::try_applied("ec2.Subnet", "main", "awscc", "subnet-current")
            .expect("fixture identifier is non-empty")
            .with_attribute("token", json!("old-token"));
        row.directives = carina_core::resource::PersistedDirectives::from_resolved(
            &carina_core::resource::Directives::default()
                .with_force_delete(true)
                .with_create_before_destroy(true)
                .with_provider_instance("west")
                .with_prevent_destroy(true),
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "awscc",
                "ec2.SecurityGroup",
                "security_group",
                None,
            )]),
        );
        row.prefixes =
            std::collections::BTreeMap::from([("name".to_string(), "prod-".to_string())]);
        row.protected = true;
        row.name_overrides.insert(
            "name".to_string(),
            carina_state::NameOverride {
                temp_value: "prod-replacement".to_string(),
                original_value: Some("prod-original".to_string()),
            },
        );
        row.binding = Some(absolute_binding("subnet"));
        row.dependency_bindings =
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "awscc", "ec2.Vpc", "vpc", None,
            )]);
        row.set_stored_explicit_for_test(crate::test_support::stored_authoring_fixture(
            carina_core::explicit::ExplicitFields::Struct {
                children: HashMap::from([(
                    "cidr_block".to_string(),
                    carina_core::explicit::ExplicitFields::Leaf,
                )]),
            },
            None,
        ));
        row = crate::fixture_resource_state_metadata(row, Some(vec!["token".to_string()]), None);
        let deposed_key = deposed_key("prior-generation");
        row.deposed.push(deposed_instance(
            deposed_key.clone(),
            "subnet-prior",
            Some("west"),
            HashMap::from([("cidr_block".to_string(), json!("10.0.0.0/24"))]),
        ));
        let mut state = StateFile::new();
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                ("cidr_block".to_string(), string_value("10.0.1.0/24")),
                ("token".to_string(), string_value("provider-token")),
            ]),
        )
        .with_identifier("subnet-current");
        let mut counts = StateRefreshCounts::default();
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("ec2.Subnet").attribute(
                AttributeSchema::optional("token", AttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            None,
            &schemas,
            " (orphan)",
            &mut counts,
        )
        .unwrap();

        let refreshed = state
            .find_resource("awscc", "ec2.Subnet", "main")
            .expect("refreshed orphan row must remain");
        assert_eq!(
            refreshed.binding.as_ref().map(|binding| binding.as_str()),
            Some("subnet")
        );
        assert_eq!(
            refreshed.dependency_bindings,
            crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                "awscc", "ec2.Vpc", "vpc", None
            )])
        );
        assert_eq!(
            refreshed.directives,
            carina_core::resource::PersistedDirectives::from_resolved(
                &carina_core::resource::Directives::default()
                    .with_force_delete(true)
                    .with_create_before_destroy(true)
                    .with_provider_instance("west")
                    .with_prevent_destroy(true),
                crate::test_support::persisted([ResolvedResourceId::with_provider_identity(
                    "awscc",
                    "ec2.SecurityGroup",
                    "security_group",
                    None
                )])
            )
        );
        assert_eq!(
            refreshed.prefixes,
            std::collections::BTreeMap::from([("name".to_string(), "prod-".to_string())])
        );
        assert!(matches!(
            &refreshed.stored_explicit_for_test().authored_for_assertion(),
            carina_core::explicit::ExplicitFields::Struct { children }
                if children.contains_key("cidr_block")
        ));
        assert_eq!(refreshed.write_only_attributes(), ["token"]);
        assert_eq!(
            refreshed
                .persisted_attributes()
                .expect("refreshed orphan has attributes")
                .get("token"),
            carina_core::value::json_to_dsl_value(&json!("old-token"))
                .unwrap()
                .map(|value| value.to_snapshot()),
            "orphan refresh must carry the previous write-only value even if the provider echoes it"
        );
        assert!(refreshed.protected);
        assert_eq!(
            refreshed.name_overrides.get("name"),
            Some(&carina_state::NameOverride {
                temp_value: "prod-replacement".to_string(),
                original_value: Some("prod-original".to_string()),
            })
        );
        assert_eq!(refreshed.deposed.len(), 1);
        assert_eq!(refreshed.deposed[0].key, deposed_key);
        assert_eq!(refreshed.deposed[0].identifier, "subnet-prior");

        let desired_ids = HashSet::new();
        let orphans = state.build_orphans(&desired_ids).into_plan_orphans();
        let plan = carina_core::differ::create_plan_for_test(
            &[],
            &[],
            &carina_core::provider::ProviderRouter::new(),
            carina_core::differ::PlanPriorStates::new(&HashMap::new(), &orphans),
            &state.build_directives(),
            &schemas,
            &RawSavedAttrs::default().lift(&schemas),
            &HashMap::new(),
            &[],
        )
        .expect("orphan plan should build");
        assert!(plan.effects().is_empty());
        assert!(matches!(
            &plan.errors()[0].kind,
            carina_core::plan::PlanErrorKind::PreventDestroy {
                action: carina_core::plan::PreventDestroyAction::DeleteRemovedFromConfiguration,
                source: carina_core::plan::PreventDestroySource::ExplicitDirective,
            }
        ));
    }

    fn refresh_reordered_list(
        color_mode: crate::output_style::ColorMode,
        list_type: AttributeType,
    ) -> StateRefreshCounts {
        let id = ResourceId::with_provider_identity("test", "example.Lists", "main", None);
        let desired = Resource::with_provider("test", "example.Lists", "main", None);
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("example.Lists", "main", "test", "lists-current")
                    .expect("fixture identifier is non-empty")
                    .with_attribute("items", json!(["a", "b"])),
            )
            .expect("test state setup must be valid");
        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "items".to_string(),
                Value::Concrete(ConcreteValue::List(vec![
                    string_value("b"),
                    string_value("a"),
                ])),
            )]),
        )
        .with_identifier("lists-current");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "test",
            (ResourceSchema::new("example.Lists")
                .attribute(AttributeSchema::optional("items", list_type).build()))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id),
            &Current::from_state(fresh),
            &mut state,
            Some(&resolved(desired)),
            &schemas,
            "",
            &mut counts,
        )
        .expect("state refresh should compare the reordered list");

        counts
    }

    #[test]
    fn current_refresh_treats_empty_non_marker_struct_and_absent_as_unchanged() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_provider_identity("test", "example.Settings", "main", None);
        let desired = resolved(Resource::with_provider(
            "test",
            "example.Settings",
            "main",
            None,
        ));
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("example.Settings", "main", "test", "settings-current")
                    .expect("fixture identifier is non-empty")
                    .with_attribute("config", json!({})),
            )
            .expect("test state setup must be valid");
        let fresh =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("settings-current");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "test",
            (ResourceSchema::new("example.Settings").attribute(
                AttributeSchema::optional(
                    "config",
                    AttributeType::struct_(
                        "Config",
                        vec![StructField::optional("label", AttributeType::string()).build()],
                    ),
                )
                .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id),
            &Current::from_state(fresh),
            &mut state,
            Some(&desired),
            &schemas,
            "",
            &mut counts,
        )
        .expect("state refresh comparison succeeds");

        assert_eq!(counts.updated, 0);
        assert_eq!(counts.unchanged, 1);
    }

    #[test]
    fn current_refresh_seeds_unrecorded_from_empty_desired_without_promoting_tags() {
        let color_mode = crate::output_style::ColorMode::Plain;
        use carina_core::differ::{Diff, diff_for_test as diff};
        use carina_core::explicit::ExplicitFields;

        let id = ResourceId::with_provider_identity("mock", "ec2.InternetGateway", "igw", None);
        let desired = resolved(Resource::with_provider(
            "mock",
            "ec2.InternetGateway",
            "igw",
            None,
        ));
        let mut prior = ResourceState::try_applied("ec2.InternetGateway", "igw", "mock", "igw-id")
            .expect("fixture identifier is non-empty");
        prior.set_stored_explicit_for_test(crate::test_support::stored_authoring_fixture(
            ExplicitFields::Unrecorded,
            None,
        ));
        let mut state = StateFile::new();
        state
            .upsert_resource(prior)
            .expect("test state setup must be valid");

        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            )]),
        )
        .with_identifier("igw-id");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (ResourceSchema::new("ec2.InternetGateway").attribute(
                AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            Some(&desired),
            &schemas,
            "",
            &mut counts,
        )
        .expect("state refresh should write the canonical provider state");

        let row = state
            .find_resource_for_id(&id)
            .expect("refreshed IGW row must remain");
        assert_eq!(
            row.stored_explicit_for_test().authored_for_assertion(),
            ExplicitFields::Struct {
                children: HashMap::new()
            },
            "refresh must repair from empty desired without promoting provider attributes"
        );
        let saved = state.build_saved_attrs().lift(&schemas);
        assert!(matches!(
            diff(
                &desired,
                &fresh,
                &saved,
                Some(&row.explicit_view()),
                schemas
                    .get_for(&desired)
                    .map(|schema| schema.schema().as_schema()),
                &carina_core::differ::exact_comparison_schema_for_tests(),
                &carina_core::references::prepare_empty_for_tests(),
            )
            .unwrap(),
            Diff::NoChange(_)
        ));
    }

    #[test]
    fn current_refresh_records_removed_tags_as_pending_removal() {
        let color_mode = crate::output_style::ColorMode::Plain;
        use carina_core::differ::{Diff, diff_for_test as diff};
        use carina_core::explicit::ExplicitFields;

        let id = ResourceId::with_provider_identity("mock", "ec2.InternetGateway", "igw", None);
        let desired = resolved(
            Resource::with_provider("mock", "ec2.InternetGateway", "igw", None)
                .with_attribute("name", Value::Concrete(ConcreteValue::String("x".into()))),
        );
        let mut prior = ResourceState::try_applied("ec2.InternetGateway", "igw", "mock", "igw-id")
            .expect("fixture identifier is non-empty")
            .with_attribute("name", json!("x"))
            .with_attribute("tags", json!({ "environment": "production" }));
        let prior_explicit = ExplicitFields::Struct {
            children: HashMap::from([
                ("name".to_string(), ExplicitFields::Leaf),
                (
                    "tags".to_string(),
                    ExplicitFields::Struct {
                        children: HashMap::from([(
                            "environment".to_string(),
                            ExplicitFields::Leaf,
                        )]),
                    },
                ),
            ]),
        };
        prior.set_stored_explicit_for_test(crate::test_support::stored_authoring_fixture(
            prior_explicit.clone(),
            None,
        ));
        let mut state = StateFile::new();
        state
            .upsert_resource(prior)
            .expect("test state setup must be valid");

        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([
                (
                    "name".to_string(),
                    Value::Concrete(ConcreteValue::String("x".into())),
                ),
                (
                    "tags".to_string(),
                    Value::Concrete(ConcreteValue::Map(IndexMap::new())),
                ),
            ]),
        )
        .with_identifier("igw-id");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            (ResourceSchema::new("ec2.InternetGateway")
                .attribute(AttributeSchema::optional("name", AttributeType::string()).build())
                .attribute(
                    AttributeSchema::optional("tags", AttributeType::map(AttributeType::string()))
                        .build(),
                ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            Some(&desired),
            &schemas,
            "",
            &mut counts,
        )
        .expect("state refresh should rebuild desired authoring and retain live pending removals");

        let row = state
            .find_resource_for_id(&id)
            .expect("refreshed IGW row must remain");
        let stored = row.stored_explicit_for_test();
        assert_eq!(
            stored.authored_for_assertion(),
            ExplicitFields::Struct {
                children: HashMap::from([("name".to_string(), ExplicitFields::Leaf)]),
            },
            "refresh must retain only prior-authored fields still in config"
        );
        assert_eq!(
            serde_json::to_value(stored.pending_for_assertion()).unwrap(),
            json!([["tags"]]),
            "refresh must record the removed tags path as a pending removal"
        );
        let saved = state.build_saved_attrs().lift(&schemas);
        let Diff::Update {
            changed_attributes, ..
        } = diff(
            &desired,
            &fresh,
            &saved,
            Some(&row.explicit_view()),
            schemas
                .get_for(&desired)
                .map(|schema| schema.schema().as_schema()),
            &carina_core::differ::exact_comparison_schema_for_tests(),
            &carina_core::references::prepare_empty_for_tests(),
        )
        .unwrap()
        else {
            panic!("refresh must preserve the pending tags removal");
        };
        assert_eq!(changed_attributes, vec!["tags".to_string()]);
    }

    fn diff_after_failed_update_and_state_refresh(
        color_mode: crate::output_style::ColorMode,
        applied: Resource,
        desired: Resource,
        provider_attributes: HashMap<String, Value>,
        changed_attribute: &str,
    ) -> (
        carina_core::differ::Diff,
        carina_core::explicit::ExplicitFields,
    ) {
        use carina_core::differ::{Diff, diff_for_test as diff};
        use carina_core::executor::AcceptedRequest;

        let id = desired.id.clone();
        let applied = resolved(applied);
        let desired = resolved(desired);
        let provider_state = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            provider_attributes,
        )
        .with_identifier("provider-id");
        let accepted_create = AcceptedRequest::from_create_permit_for_test(
            &carina_core::test_utils::prepared_write::create_permit(&applied),
        );
        let prior = ResourceState::from_provider_state_for_resource_and_schema(
            &applied,
            &provider_state,
            None,
            None,
            RowBasis::Applied(&accepted_create),
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("accepted create should establish the original authoring tree");
        let mut prior_state = StateFile::new();
        prior_state
            .upsert_resource(prior.clone())
            .expect("prior row should be valid");
        let prior_saved = prior_state.build_saved_attrs().lift(&SchemaRegistry::new());
        let Diff::Update {
            changed_attributes, ..
        } = diff(
            &desired,
            &provider_state,
            &prior_saved,
            Some(&prior.explicit_view()),
            None,
            &carina_core::differ::exact_comparison_schema_for_tests(),
            &carina_core::references::prepare_empty_for_tests(),
        )
        .unwrap()
        else {
            panic!("the Applied row must initially plan the nested removal");
        };
        assert_eq!(changed_attributes, vec![changed_attribute.to_string()]);

        // A failed update has no Applied result, so apply writeback carries the
        // fresh pre-update provider state against the new desired resource.
        let failed_writeback = ResourceState::from_provider_state_for_resource_and_schema(
            &desired,
            &provider_state,
            Some(&prior),
            None,
            RowBasis::Carried,
            None,
            &carina_core::differ::exact_comparison_context_for_tests(),
        )
        .expect("failed update should carry provider state");
        let mut refreshed_state = StateFile::new();
        refreshed_state
            .upsert_resource(failed_writeback)
            .expect("failed-update row should be valid");

        // Exercise the state-refresh write path between the failed update and
        // the next plan. The provider still reports the pre-update value.
        let mut counts = StateRefreshCounts::default();
        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(provider_state.clone()),
            &mut refreshed_state,
            Some(&desired),
            &SchemaRegistry::new(),
            "",
            &mut counts,
        )
        .expect("state refresh should write the fresh provider state");

        let refreshed = refreshed_state
            .find_resource_for_id(&id)
            .expect("refreshed row should remain");
        let explicit = refreshed
            .stored_explicit_for_test()
            .authored_for_assertion();
        let view = refreshed.explicit_view();
        let saved = refreshed_state
            .build_saved_attrs()
            .lift(&SchemaRegistry::new());
        (
            diff(
                &desired,
                &provider_state,
                &saved,
                Some(&view),
                None,
                &carina_core::differ::exact_comparison_schema_for_tests(),
                &carina_core::references::prepare_empty_for_tests(),
            )
            .unwrap(),
            explicit,
        )
    }

    #[test]
    fn state_refresh_nested_struct_pending_removal_after_failed_update_is_replanned() {
        let color_mode = crate::output_style::ColorMode::Plain;
        use carina_core::differ::Diff;

        let settings = |description: Option<&str>| {
            let mut fields = IndexMap::from([(
                "enabled".to_string(),
                Value::Concrete(ConcreteValue::Bool(true)),
            )]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let applied_settings = settings(Some("web"));
        let applied = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("settings", applied_settings.clone());
        let desired = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("settings", settings(None));

        let (result, explicit) = diff_after_failed_update_and_state_refresh(
            color_mode,
            applied,
            desired,
            HashMap::from([("settings".to_string(), applied_settings)]),
            "settings",
        );
        assert!(
            matches!(
                result,
                Diff::Update {
                    ref changed_attributes,
                    ..
                } if changed_attributes == &["settings".to_string()]
            ),
            "state refresh must preserve the pending nested struct removal; explicit={explicit:#?}, diff={result:#?}"
        );
    }

    #[test]
    fn state_refresh_list_element_nested_pending_removal_after_failed_update_is_replanned() {
        let color_mode = crate::output_style::ColorMode::Plain;
        use carina_core::differ::Diff;

        let rule = |port, description: Option<&str>| {
            let mut fields = IndexMap::from([(
                "port".to_string(),
                Value::Concrete(ConcreteValue::Int(port)),
            )]);
            if let Some(description) = description {
                fields.insert(
                    "description".to_string(),
                    Value::Concrete(ConcreteValue::String(description.to_string().into())),
                );
            }
            Value::Concrete(ConcreteValue::Map(fields))
        };
        let applied_rules = Value::Concrete(ConcreteValue::List(vec![
            rule(80, Some("web")),
            rule(443, None),
        ]));
        let desired_rules =
            Value::Concrete(ConcreteValue::List(vec![rule(80, None), rule(443, None)]));
        let applied = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("rules", applied_rules.clone());
        let desired = Resource::with_provider("mock", "test.Resource", "main", None)
            .with_attribute("rules", desired_rules);

        let (result, explicit) = diff_after_failed_update_and_state_refresh(
            color_mode,
            applied,
            desired,
            HashMap::from([("rules".to_string(), applied_rules)]),
            "rules",
        );
        assert!(
            matches!(
                result,
                Diff::Update {
                    ref changed_attributes,
                    ..
                } if changed_attributes == &["rules".to_string()]
            ),
            "state refresh must preserve the pending list-element removal; explicit={explicit:#?}, diff={result:#?}"
        );
    }

    #[test]
    fn current_refresh_ignores_reordered_unordered_list() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let counts = refresh_reordered_list(
            color_mode,
            AttributeType::unordered_list(AttributeType::string()),
        );

        assert_eq!(counts.updated, 0);
        assert_eq!(counts.unchanged, 1);
    }

    #[test]
    fn current_refresh_reports_reordered_ordered_list() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let counts =
            refresh_reordered_list(color_mode, AttributeType::list(AttributeType::string()));

        assert_eq!(counts.updated, 1);
        assert_eq!(counts.unchanged, 0);
    }

    #[test]
    fn current_refresh_ignores_reordered_unordered_string_or_list_union() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let counts = refresh_reordered_list(
            color_mode,
            AttributeType::union(vec![
                AttributeType::string(),
                AttributeType::unordered_list(AttributeType::string()),
            ]),
        );

        assert_eq!(counts.updated, 0);
        assert_eq!(counts.unchanged, 1);
    }

    #[test]
    fn current_refresh_reports_reordered_ordered_string_or_list_union() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let counts = refresh_reordered_list(
            color_mode,
            AttributeType::union(vec![
                AttributeType::string(),
                AttributeType::list(AttributeType::string()),
            ]),
        );

        assert_eq!(counts.updated, 1);
        assert_eq!(counts.unchanged, 0);
    }

    #[test]
    fn current_orphan_refresh_rehashes_existing_hash_without_desired_secret() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("db.Instance", "main", "awscc", "db-current")
                    .expect("fixture identifier is non-empty")
                    .with_attribute("password", structural_legacy_secret(&"ab".repeat(32))),
            )
            .expect("test state setup must be valid");
        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([("password".to_string(), string_value("plain-secret"))]),
        )
        .with_identifier("db-current");
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            None,
            &SchemaRegistry::new(),
            " (orphan)",
            &mut counts,
        )
        .unwrap();

        let persisted = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .persisted_attributes();
        let encoded = encoded_persisted_attributes(
            persisted.expect("refreshed current row has applied attributes"),
        );
        let stored = structural_secret_digest(
            encoded
                .get("password")
                .expect("password should remain a stored secret hash"),
        );
        assert!(stored.starts_with("$argon2id$"), "got {stored}");
        assert!(!stored.contains("plain-secret"));
        assert_eq!(counts.updated, 1);
        assert_eq!(counts.unchanged, 0);
    }

    #[test]
    fn current_orphan_refresh_merges_nested_secret_hash_per_leaf_and_converges() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None);
        let previous_tags = json!({
            "Name": "old-name",
            "SecretTag": structural_legacy_secret(&"ab".repeat(32)),
        });
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-current")
                    .expect("fixture identifier is non-empty")
                    .with_attribute("tags", previous_tags),
            )
            .expect("test state setup must be valid");
        let mut provider_tags = indexmap::IndexMap::new();
        provider_tags.insert("Name".to_string(), string_value("new-name"));
        provider_tags.insert("SecretTag".to_string(), string_value("plain-secret"));
        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([(
                "tags".to_string(),
                Value::Concrete(ConcreteValue::Map(provider_tags)),
            )]),
        )
        .with_identifier("vpc-current");
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            None,
            &SchemaRegistry::new(),
            " (orphan)",
            &mut counts,
        )
        .unwrap();

        let persisted = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .unwrap()
            .persisted_attributes();
        let encoded = encoded_persisted_attributes(
            persisted.expect("refreshed current row has applied attributes"),
        );
        let stored_tags = encoded.get("tags").expect("tags should be stored");
        assert_eq!(stored_tags["Name"], json!("new-name"));
        let secret = structural_secret_digest(&stored_tags["SecretTag"]);
        assert!(secret.starts_with("$argon2id$"), "got {secret}");
        assert!(!secret.contains("plain-secret"));
        assert_eq!(counts.updated, 1);
        assert_eq!(counts.unchanged, 0);

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            None,
            &SchemaRegistry::new(),
            " (orphan)",
            &mut counts,
        )
        .unwrap();

        let persisted_again = state
            .find_resource("awscc", "ec2.Vpc", "main")
            .unwrap()
            .persisted_attributes();
        let encoded_again = encoded_persisted_attributes(
            persisted_again.expect("refreshed current row has applied attributes"),
        );
        let stored_again = encoded_again
            .get("tags")
            .expect("tags should still be stored");
        assert_eq!(stored_again, stored_tags);
        assert_eq!(counts.updated, 1);
        assert_eq!(counts.unchanged, 1);
    }

    #[test]
    fn current_refresh_drops_schema_write_only_plaintext_absent_from_desired() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None);
        let mut state = StateFile::new();
        state
            .upsert_resource(
                ResourceState::try_applied("db.Instance", "main", "awscc", "db-current")
                    .expect("fixture identifier is non-empty"),
            )
            .expect("test state setup must be valid");
        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([("password".to_string(), string_value("plain-secret"))]),
        )
        .with_identifier("db-current");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("db.Instance").attribute(
                AttributeSchema::optional("password", AttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            Some(&resolved(desired.clone())),
            &schemas,
            "",
            &mut counts,
        )
        .unwrap();

        let row = state.find_resource("awscc", "db.Instance", "main").unwrap();
        assert!(
            !row.persisted_attributes()
                .expect("row has applied attributes")
                .contains_key("password"),
            "write-only plaintext must not be persisted by refresh"
        );
        assert_eq!(counts.updated, 0);
        assert_eq!(counts.unchanged, 1);
    }

    #[test]
    fn current_refresh_carries_previous_write_only_value_instead_of_desired() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None)
            .with_attribute("password", string_value("new"));
        let existing = ResourceState::try_applied("db.Instance", "main", "awscc", "db-current")
            .expect("fixture identifier is non-empty")
            .with_attribute("password", json!("old"));
        let existing = crate::fixture_resource_state_metadata(
            existing,
            Some(vec!["password".to_string()]),
            None,
        );
        let mut state = StateFile::new();
        state
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let fresh =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("db-current");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("db.Instance").attribute(
                AttributeSchema::optional("password", AttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id),
            &Current::from_state(fresh),
            &mut state,
            Some(&resolved(desired)),
            &schemas,
            "",
            &mut StateRefreshCounts::default(),
        )
        .expect("state refresh should write the refreshed row");

        let row = state.find_resource("awscc", "db.Instance", "main").unwrap();
        assert_eq!(
            row.persisted_attributes()
                .expect("row has applied attributes")
                .get("password"),
            carina_core::value::json_to_dsl_value(&json!("old"))
                .unwrap()
                .map(|value| value.to_snapshot()),
        );
        assert_eq!(row.write_only_attributes(), ["password"]);
    }

    #[test]
    fn current_refresh_carries_plain_raw_legacy_marker_in_write_only_attribute() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let marker = format!("{LEGACY_SECRET_PREFIX}{}", "ab".repeat(32));
        let desired = Resource::with_provider("awscc", "db.Instance", "main", None)
            .with_attribute("password", string_value("new-value"));
        let existing = ResourceState::try_applied("db.Instance", "main", "awscc", "db-current")
            .expect("fixture identifier is non-empty")
            .with_attribute("password", json!(marker.clone()));
        let existing = crate::fixture_resource_state_metadata(
            existing,
            Some(vec!["password".to_string()]),
            None,
        );
        let mut state = StateFile::new();
        state
            .upsert_resource(existing)
            .expect("test state setup must be valid");
        let fresh =
            State::<carina_core::resource::NoPlaceholder>::existing(id.clone(), HashMap::new())
                .with_identifier("db-current");
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("db.Instance").attribute(
                AttributeSchema::optional("password", AttributeType::string())
                    .write_only()
                    .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            Some(&resolved(desired)),
            &schemas,
            "",
            &mut StateRefreshCounts::default(),
        )
        .expect("marker-shaped write-only plaintext must remain an ordinary string");

        let row = state
            .find_resource("awscc", "db.Instance", "main")
            .expect("refreshed row must remain");
        assert_eq!(
            row.persisted_attributes()
                .expect("row has applied attributes")
                .get("password"),
            carina_core::value::json_to_dsl_value(&json!(marker))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_hydrates_unreturned_attributes() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let mut row = ResourceState::new("db.Instance", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("hydrate-key"),
            "db-old",
            None,
            HashMap::from([
                ("description".to_string(), json!("kept from state")),
                ("endpoint".to_string(), json!("old.example")),
            ]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "db.Instance", "main", None);
        let provider = DeposedRefreshTestProvider::default()
            .with_saved_attr_hydration()
            .with_read_state(
                &id,
                "db-old",
                State::<carina_core::resource::NoPlaceholder>::existing(
                    id.clone(),
                    HashMap::from([("endpoint".to_string(), string_value("new.example"))]),
                )
                .with_identifier("db-old"),
            );
        let provider = std::sync::Arc::new(provider);
        let mut boundary_schemas = SchemaRegistry::new();
        boundary_schemas.insert(
            "awscc",
            carina_core::schema::ResourceSchema::new("db.Instance")
                .validate()
                .unwrap(),
        );
        let provider_boundary = crate::provider_text_fixtures::boundary_with_components(
            Box::new(std::sync::Arc::clone(&provider)),
            Box::new(std::sync::Arc::clone(&provider)),
            &boundary_schemas,
        );

        let summary = refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let attrs = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        assert_eq!(
            attrs.get("endpoint"),
            carina_core::value::json_to_dsl_value(&json!("new.example"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            attrs.get("description"),
            carina_core::value::json_to_dsl_value(&json!("kept from state"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            summary,
            DeposedRefreshSummary {
                total_generations: 1,
                removed_generations: 0,
                updated_generations: 1,
                failed_generations: 0,
            }
        );
    }

    #[tokio::test]
    async fn refresh_deposed_generation_lifts_enum_state_and_is_stable() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "awscc",
            (ResourceSchema::new("service.Widget").attribute(
                AttributeSchema::optional(
                    "status",
                    AttributeType::enum_(
                        carina_core::schema::enum_identity("Status", Some("awscc.service.Widget")),
                        Some(vec!["Enabled".to_string()]),
                        vec![("Enabled".to_string(), "enabled".to_string())],
                        None,
                        None,
                    ),
                )
                .build(),
            ))
            .validate()
            .expect("schema fixture must be valid"),
        );

        let mut state = StateFile::new();
        let mut row = ResourceState::new("service.Widget", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("enum-key"),
            "widget-old",
            None,
            HashMap::from([("status".to_string(), json!("Enabled"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "service.Widget", "main", None);
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &id,
            "widget-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([("status".to_string(), string_value("Enabled"))]),
            )
            .with_identifier("widget-old"),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
        let desired = Resource::with_provider("awscc", "service.Widget", "main", None);

        let first = refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            std::slice::from_ref(&resolved(desired.clone())),
            &schemas,
            &ShutdownToken::running(),
        )
        .await
        .unwrap();
        assert_eq!(
            first,
            DeposedRefreshSummary {
                total_generations: 1,
                removed_generations: 0,
                updated_generations: 1,
                failed_generations: 0,
            }
        );
        let after_first = state
            .find_resource("awscc", "service.Widget", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes()
            .clone();
        let after_first_json = encoded_persisted_attributes(&after_first);
        assert!(
            after_first_json["status"].get("$enum").is_some(),
            "enum state should be stored in canonical enum shape"
        );

        let second = refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            std::slice::from_ref(&resolved(desired.clone())),
            &schemas,
            &ShutdownToken::running(),
        )
        .await
        .unwrap();
        let after_second = state
            .find_resource("awscc", "service.Widget", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes()
            .clone();

        assert_eq!(
            second,
            DeposedRefreshSummary {
                total_generations: 1,
                removed_generations: 0,
                updated_generations: 0,
                failed_generations: 0,
            }
        );
        assert_eq!(after_second, after_first);
    }

    #[tokio::test]
    async fn refresh_deposed_generation_matches_masking_authority_by_provider_instance() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let mut state = StateFile::new();
        let mut row = ResourceState::new("db.Instance", "main", "awscc");
        row.deposed.push(deposed_instance(
            deposed_key("west-key"),
            "db-old",
            Some("west"),
            HashMap::from([("password".to_string(), json!("old-plain"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity(
            "awscc",
            "db.Instance",
            "main",
            Some("west".to_string()),
        );
        let provider = DeposedRefreshTestProvider::default().with_read_state(
            &id,
            "db-old",
            State::<carina_core::resource::NoPlaceholder>::existing(
                id.clone(),
                HashMap::from([("password".to_string(), string_value("plain-secret"))]),
            )
            .with_identifier("db-old"),
        );
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));
        let wrong_instance =
            Resource::with_provider("awscc", "db.Instance", "main", Some("east".to_string()))
                .with_attribute(
                    "password",
                    Value::Deferred(DeferredValue::Secret(
                        carina_core::resource::SecretPayload::from_observation(string_value(
                            "plain-secret",
                        )),
                    )),
                );
        let right_instance =
            Resource::with_provider("awscc", "db.Instance", "main", Some("west".to_string()));

        refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[resolved(wrong_instance), resolved(right_instance)],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let persisted = state
            .find_resource("awscc", "db.Instance", "main")
            .unwrap()
            .deposed[0]
            .persisted_attributes();
        let encoded = encoded_persisted_attributes(persisted);
        let stored = encoded
            .get("password")
            .and_then(|value| value.as_str())
            .expect("password should remain plaintext because west desired is not secret");
        assert_eq!(stored, "plain-secret");
    }

    #[tokio::test]
    async fn refresh_deposed_generation_read_error_leaves_entry_untouched() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let key = deposed_key("error-key");
        let mut state = StateFile::new();
        let mut row = ResourceState::new("ec2.Vpc", "main", "awscc");
        row.deposed.push(deposed_instance(
            key.clone(),
            "vpc-old",
            None,
            HashMap::from([("vpc_id".to_string(), json!("vpc-old"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");

        let id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None);
        let provider =
            DeposedRefreshTestProvider::default().with_read_error(&id, "vpc-old", "read failed");
        let provider = std::sync::Arc::new(provider);
        let provider_boundary =
            crate::provider_text_fixtures::boundary(Box::new(std::sync::Arc::clone(&provider)));

        let summary = refresh_deposed_generations_until_cancelled(
            color_mode,
            &provider_boundary,
            &carina_state::PreparedRows::from_state(
                Some(&state),
                &carina_state::ResolvedRemovedClaims::resolve(&[], None),
            )
            .refreshable,
            &mut state,
            &[],
            &SchemaRegistry::new(),
            &ShutdownToken::running(),
        )
        .await
        .unwrap();

        let row = state.find_resource("awscc", "ec2.Vpc", "main").unwrap();
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].key, key);
        assert_eq!(
            row.deposed[0].persisted_attributes().get("vpc_id"),
            carina_core::value::json_to_dsl_value(&json!("vpc-old"))
                .unwrap()
                .map(|value| value.to_snapshot())
        );
        assert_eq!(
            summary,
            DeposedRefreshSummary {
                total_generations: 1,
                removed_generations: 0,
                updated_generations: 0,
                failed_generations: 1,
            }
        );
    }

    #[test]
    fn current_instance_refresh_preserves_deposed_entries() {
        let color_mode = crate::output_style::ColorMode::Plain;
        let key = deposed_key("old-key");
        let id = ResourceId::with_provider_identity("awscc", "ec2.Vpc", "main", None);
        let mut state = StateFile::new();
        let mut row = ResourceState::try_applied("ec2.Vpc", "main", "awscc", "vpc-current")
            .expect("fixture identifier is non-empty")
            .with_attribute("vpc_id", json!("vpc-current"));
        row.deposed.push(deposed_instance(
            key.clone(),
            "vpc-old",
            None,
            HashMap::from([("vpc_id".to_string(), json!("vpc-old"))]),
        ));
        state
            .upsert_resource(row)
            .expect("test state setup must be valid");
        let desired = Resource::with_provider("awscc", "ec2.Vpc", "main", None);
        let fresh = State::<carina_core::resource::NoPlaceholder>::existing(
            id.clone(),
            HashMap::from([("vpc_id".to_string(), string_value("vpc-current"))]),
        )
        .with_identifier("vpc-current");
        let mut counts = StateRefreshCounts::default();

        diff_display_update_resource(
            color_mode,
            &ResolvedResourceId::new(id.clone()),
            &Current::from_state(fresh.clone()),
            &mut state,
            Some(&resolved(desired.clone())),
            &SchemaRegistry::new(),
            "",
            &mut counts,
        )
        .unwrap();

        let row = state.find_resource("awscc", "ec2.Vpc", "main").unwrap();
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].key, key);
        assert_eq!(row.deposed[0].identifier, "vpc-old");
    }

    // --- run_force_unlock tests ---

    #[tokio::test]
    async fn force_unlock_without_backend_uses_local_backend() {
        let color_mode = crate::output_style::ColorMode::Plain;
        // When no backend block is configured, run_force_unlock should
        // fall back to the anchored default local backend instead of erroring with
        // "No backend configuration found. force-unlock requires a backend."
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        // Use the state fixture which has no backend block
        let path = PathBuf::from(format!("{}/tests/fixtures/state", manifest_dir));
        let provider_context = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());

        // Call force-unlock with a dummy lock ID.
        // The local backend will return LockNotFound because there is no lock file,
        // but crucially it should NOT return "No backend configuration found".
        let result = run_force_unlock(color_mode, "dummy-lock-id", &path, &provider_context).await;

        // Should get LockNotFound (the local backend works), not a config error
        match &result {
            Err(AppError::Config(msg)) if msg.contains("Lock with ID") => {
                // Expected: local backend found no lock file for the dummy ID
            }
            Err(AppError::Config(msg)) if msg.contains("No backend configuration found") => {
                panic!(
                    "force-unlock should fall back to local backend, got: {}",
                    msg
                );
            }
            Ok(()) => {
                panic!("expected LockNotFound error for dummy lock ID, got Ok");
            }
            other => {
                panic!("unexpected error: {:?}", other);
            }
        }
    }

    // --- build_plan_from_state tests ---

    #[test]
    fn build_plan_from_state_creates_read_effects() {
        let state = load_fixture_state();
        let plan = build_plan_from_state(&state);

        assert_eq!(plan.effects().len(), 3);
        for effect in plan.effects() {
            assert_eq!(effect.kind(), "read");
        }
    }

    #[test]
    fn build_plan_from_state_preserves_bindings() {
        let state = load_fixture_state();
        let plan = build_plan_from_state(&state);

        let vpc_effect = &plan.effects()[0];
        assert_eq!(
            vpc_effect
                .binding_address()
                .as_deref()
                .map(carina_core::resource::BindingAddress::as_str),
            Some("vpc"),
        );
    }

    #[test]
    fn build_plan_from_state_preserves_attributes() {
        let state = load_fixture_state();
        let plan = build_plan_from_state(&state);

        let Effect::Read {
            resource: vpc_resource,
        } = &plan.effects()[0]
        else {
            panic!("refresh read")
        };
        assert!(vpc_resource.attributes.contains_key("cidr_block"));
        assert!(vpc_resource.attributes.contains_key("vpc_id"));
    }

    #[test]
    fn build_plan_from_state_empty() {
        let state = StateFile::new();
        let plan = build_plan_from_state(&state);
        assert!(plan.effects().is_empty());
    }

    #[test]
    fn build_plan_from_state_preserves_dependency_bindings() {
        let state = load_fixture_state();
        let plan = build_plan_from_state(&state);

        // subnet depends on vpc
        let Effect::Read {
            resource: subnet_resource,
        } = &plan.effects()[1]
        else {
            panic!("refresh read")
        };
        assert_eq!(
            subnet_resource.value_dependencies(),
            &state.resources()[1]
                .dependency_bindings
                .to_resolved_dependencies()
        );
    }

    #[test]
    fn deferred_data_source_state_refresh_warning_names_read_and_missing_upstream() {
        let resource: DataSource = DataSource::with_provider("mock", "iam.Roles", "roles", None);
        let warning = format_deferred_state_refresh_warning(
            &resource,
            &[UnresolvedDataSourceInput::collect(
                "name_regex",
                &Value::Deferred(carina_core::resource::DeferredValue::ResourceRef {
                    path: carina_core::resource::AccessPath::new("target_role", "role_name")
                        .resolve_root_for_test(),
                }),
            )
            .unwrap()],
        );

        assert!(warning.contains("mock.iam.Roles.roles"));
        assert!(warning.contains("target_role.role_name"));
        assert!(warning.contains("skipped refreshing data source"));
    }

    #[test]
    fn deferred_data_source_state_refresh_warning_names_recorded_dependency() {
        let mut resource: DataSource =
            DataSource::with_provider("mock", "iam.Roles", "roles", None);
        resource
            .dependencies
            .value_bindings
            .insert(absolute_binding("registry_publish.target"));

        let warning = format_deferred_state_refresh_warning(&resource, &[]);

        assert!(
            warning.contains("registry_publish.target"),
            "warning must name the recorded dependency that caused deferral: {warning}"
        );
        assert!(!warning.trim_end().ends_with(':'));
    }

    // --- carina#3338: module-prefixed bindings ---

    #[test]
    fn lookup_module_prefixed_binding_full_resource() {
        // `let r = usecase { … }` produces resources whose binding is
        // stored as `r.<inner>` in state. `carina state list` already
        // prints `r.distribution` as the display name — `state lookup`
        // must accept the same address.
        let state = load_fixture("state_lookup_modules_exports");
        let output = format_state_lookup(&state, "r.distribution", false).unwrap();
        assert!(
            output.contains("E2E954VKWYKT8K"),
            "expected full-resource lookup of r.distribution to include the id; got: {}",
            output
        );
    }

    #[test]
    fn lookup_module_prefixed_binding_attribute() {
        // `r.distribution.id` must resolve to the `id` attribute on
        // the resource whose binding is `r.distribution` — the actual
        // command users want to script against.
        let state = load_fixture("state_lookup_modules_exports");
        let output = format_state_lookup(&state, "r.distribution.id", false).unwrap();
        assert_eq!(output, "E2E954VKWYKT8K");
    }

    #[test]
    fn lookup_module_prefixed_binding_attribute_json() {
        let state = load_fixture("state_lookup_modules_exports");
        let output = format_state_lookup(&state, "r.distribution.id", true).unwrap();
        assert_eq!(output, "\"E2E954VKWYKT8K\"");
    }

    #[test]
    fn lookup_mistyped_module_prefixed_address_names_full_query() {
        // Regression pin: when neither rule (1) nor (2) matches, the
        // error must name the full query — not just the head before
        // the first dot. A user who typed `r.bogus.id` should see
        // their typo in the message, not the unhelpful `r`.
        let state = load_fixture("state_lookup_modules_exports");
        let err = format_state_lookup(&state, "r.bogus.id", false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("'r.bogus.id'"),
            "expected error to quote the full query; got: {}",
            msg
        );
    }

    #[test]
    fn lookup_module_prefixed_outer_alone_errors() {
        // `r` by itself is not a resource — only `r.<inner>` is. The
        // error message should reflect the actual unresolved address.
        let state = load_fixture("state_lookup_modules_exports");
        let err = format_state_lookup(&state, "r", false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("'r'"),
            "expected error mentioning 'r' was unresolved; got: {}",
            msg
        );
    }

    #[test]
    fn find_resource_by_module_prefixed_binding() {
        let state = load_fixture("state_lookup_modules_exports");
        let found = find_resource_by_query(&state, "r.distribution").unwrap();
        assert_eq!(found.resource_type, "cloudfront.Distribution");
    }

    #[test]
    fn lookup_exports_is_an_ordinary_resource_address() {
        let state = load_fixture("state_lookup_modules_exports");
        let error = format_state_lookup(&state, "exports", false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Resource 'exports' not found in state")
        );
    }

    #[test]
    fn lookup_resource_binding_named_exports() {
        let mut state = StateFile::new();
        let mut rs = ResourceState::new("ec2.Vpc", "exports-vpc", "awscc");
        rs.binding = Some(absolute_binding("exports"));
        rs.set_persisted_attribute("vpc_id".to_string(), serde_json::json!("vpc-from-resource"));
        state
            .upsert_resource(rs)
            .expect("test state setup must be valid");
        let output = format_state_lookup(&state, "exports.vpc_id", false).unwrap();
        assert_eq!(output, "vpc-from-resource");
    }

    #[test]
    fn completion_module_prefixed_bindings() {
        // Tab-completion must offer module-prefixed bindings as
        // candidates, otherwise the operator has no way to discover
        // them short of reading the JSON.
        let state = load_fixture("state_lookup_modules_exports");
        let candidates = complete_state_lookup_from(&state, "r.");
        let values = candidate_values(&candidates);
        assert!(
            values.contains(&"r.bucket".to_string()),
            "expected r.bucket among completions; got: {:?}",
            values
        );
        assert!(
            values.contains(&"r.distribution".to_string()),
            "expected r.distribution among completions; got: {:?}",
            values
        );
        assert!(
            values.contains(&"r.zone".to_string()),
            "expected r.zone among completions; got: {:?}",
            values
        );
    }

    #[test]
    fn completion_attribute_on_module_prefixed_binding() {
        // After typing `r.distribution.` the completer must resolve
        // the module-prefixed binding and offer that resource's
        // attribute keys, not collapse to top-level bindings.
        // Pins the longest-prefix resolver wiring in the completion
        // path (distinct logic from `format_state_lookup`).
        let state = load_fixture("state_lookup_modules_exports");
        let candidates = complete_state_lookup_from(&state, "r.distribution.");
        let values = candidate_values(&candidates);
        assert!(
            values.contains(&"r.distribution.id".to_string()),
            "expected r.distribution.id among completions; got: {:?}",
            values
        );
        assert!(
            values.contains(&"r.distribution.domain_name".to_string()),
            "expected r.distribution.domain_name among completions; got: {:?}",
            values
        );
    }

    #[test]
    fn completion_does_not_offer_exports() {
        let state = load_fixture("state_lookup_modules_exports");
        assert!(complete_state_lookup_from(&state, "exports").is_empty());
    }
}
