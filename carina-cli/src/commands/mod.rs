pub mod apply;
pub mod deps;
pub mod destroy;
pub mod docs;
pub mod export;
pub mod fmt;
pub mod init;
pub mod lint;
pub mod migrate_state;
pub mod module;
pub mod plan;
pub mod providers;
pub(crate) mod shared;
pub mod skills;
pub mod state;
pub(crate) mod state_output;
pub mod validate;

use carina_core::paths::ResolvedPath;
use std::collections::HashMap;
use std::path::Path;

use crate::output_style::Colorize;
use carina_core::config_loader::{DuplicateDeclaration, UnresolvedConfigSnapshot};
use carina_core::module_resolver;
use carina_core::parser::BackendConfig;
#[cfg(test)]
use carina_core::parser::ProviderContext;
use carina_core::resource::{BindingAddress, PlaceholderKind};
use carina_core::validation::admission::configuration::backend::LocatedBackendError;
use carina_state::{
    BackendConfig as StateBackendConfig, BackendDrift, BackendLock, BackendSelection,
    MutationBackendSelection, ResolvedReadBackend, VerifiedMutationBackendSelection,
};

pub use carina_state::{BackendDriftStatus, inspect_backend_drift};

use crate::error::AppError;
use crate::module_walk::ModuleWalk;
#[cfg(any(test, feature = "test-utils"))]
use crate::wiring::ProviderLoad;
use crate::wiring::{
    FullValidation, NonEmptyValidationErrors, ParserCanonicalResourcePair, ValidationMode,
    ValidationProviderCatalog, ValidationProviderCatalogExt, WiringContext,
    compute_anonymous_identifiers_with_policy_with_ctx,
    compute_parser_pair_anonymous_identifiers_with_policy_with_ctx, resolve_file_names_with_ctx,
    validate_deferred_populate_refs_with_ctx,
    validate_module_attribute_refs_after_expansion_failure, validate_module_internal_ref_types,
    validate_no_backend_in_modules, validate_no_exports_in_modules,
    validate_no_provider_in_modules, validate_no_state_blocks_in_modules,
    validate_no_upstream_states_in_modules, validate_wait_bindings_with_ctx,
};
use carina_core::hint::ProjectCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftCommand {
    Apply,
    Destroy,
    RefreshState,
    ForgetState,
}

impl DriftCommand {
    fn verb_phrase(self) -> &'static str {
        match self {
            Self::Apply => "Cannot apply",
            Self::Destroy => "Cannot destroy",
            Self::RefreshState => "Cannot refresh state",
            Self::ForgetState => "Cannot forget state",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackendLockRequirement {
    AllowMissing,
    RequirePresent,
}

/// Required warning behavior for a lock-aware backend read.
///
/// Making this an argument to [`resolve_backend_for_read`] prevents callers
/// from obtaining a readable backend before choosing how pending-migration
/// drift is surfaced.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ReadBackendWarningPolicy<'a> {
    /// A top-level command reading the current project's state.
    CommandBoundary { project_dir: &'a Path },
    /// An `upstream_state` read, deduplicated by canonical source directory.
    UpstreamSource {
        source_dir: &'a ResolvedPath,
        runtime: &'a crate::runtime::CommandRuntime,
    },
}

/// Resolve the backend for a read-only state operation.
///
/// Every project-backed read goes through this function. If the configured
/// backend differs from `carina-backend.lock`, the returned
/// [`ResolvedReadBackend`] points at the locked old backend. A warning policy
/// is mandatory and is applied before the readable backend is returned.
pub(crate) async fn resolve_backend_for_read<P: PlaceholderKind, B: BindingAddress>(
    color_mode: crate::output_style::ColorMode,
    base_dir: &ResolvedPath,
    command_path: &Path,
    backend_config: Option<&BackendConfig<P, B>>,
    lock_requirement: BackendLockRequirement,
    warning_policy: ReadBackendWarningPolicy<'_>,
) -> Result<ResolvedReadBackend, AppError> {
    let selection = BackendSelection::for_read(base_dir, backend_config)?;
    if lock_requirement == BackendLockRequirement::RequirePresent && !selection.lock_present() {
        return Err(AppError::Config(format!(
            "Backend lock file not found. Run `{}` to initialize the project.",
            ProjectCommand::new("init", command_path)
        )));
    }
    let backend = selection
        .resolve_with_drift_warning(|drift| {
            emit_read_backend_drift_warning(color_mode, drift, warning_policy);
        })
        .await?;
    Ok(backend)
}

pub fn verify_for_mutation<'a, P: PlaceholderKind + 'a, B: BindingAddress + 'a>(
    project_dir: &ResolvedPath,
    command_path: &Path,
    backend_config: impl Into<carina_state::BackendConfigurationSource<'a, P, B>>,
    command: DriftCommand,
) -> Result<VerifiedMutationBackendSelection, AppError> {
    match BackendSelection::verified_for_mutation(project_dir, backend_config)? {
        MutationBackendSelection::MissingLock { path } => Err(AppError::Config(format!(
            "Backend lock file not found at {}. Run `{}` to initialize the project.",
            path.display(),
            ProjectCommand::new("init", command_path)
        ))),
        MutationBackendSelection::Verified(selection) => Ok(selection),
        MutationBackendSelection::Drifted(drift) => Err(AppError::Config(drift_error_message(
            command,
            drift.existing(),
            drift.configured(),
            command_path,
        ))),
    }
}

fn emit_read_backend_drift_warning(
    color_mode: crate::output_style::ColorMode,
    drift: &BackendDrift,
    policy: ReadBackendWarningPolicy<'_>,
) {
    let warning = match policy {
        ReadBackendWarningPolicy::CommandBoundary { project_dir } => {
            drift_warning(drift.existing(), drift.configured(), project_dir)
        }
        ReadBackendWarningPolicy::UpstreamSource {
            source_dir,
            runtime,
        } => {
            if !runtime.first_upstream_warning(source_dir) {
                return;
            }

            upstream_backend_drift_warning(drift, &source_dir.source_label())
        }
    };

    eprintln!("{}", warning.yellow(color_mode));
}

fn upstream_backend_drift_warning(drift: &BackendDrift, source: &Path) -> String {
    format!(
        "upstream_state source {} has a pending backend migration; reading its OLD backend \
         recorded in carina-backend.lock.\n{}\nRun `{}` to migrate that upstream state.",
        source.display(),
        drift.existing().describe_diff(drift.configured()),
        ProjectCommand::new("init --migrate-state", source),
    )
}

/// Build a local backend through carina-state's feature-gated test utility.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn local_backend_for_test(
    path: impl AsRef<Path>,
) -> Box<dyn carina_state::StateBackend> {
    carina_state::local_backend_for_test(path.as_ref().to_path_buf())
}

fn backend_drift_header(existing: &BackendLock, configured: &BackendLock) -> String {
    format!(
        "Backend configuration changed since the last state migration:\n{}",
        existing.describe_diff(configured)
    )
}

pub fn drift_warning(
    existing: &BackendLock,
    configured: &BackendLock,
    project_dir: &Path,
) -> String {
    format!(
        "{}\n\n    Until migration completes, Carina reads state from the OLD backend recorded in carina-backend.lock.\n    \
         Before running apply, destroy, or state refresh, run `{}`\n    \
         to migrate state from the OLD backend to the new one.\n\n    \
         To revert instead, restore the backend block to match the lock.",
        backend_drift_header(existing, configured),
        ProjectCommand::new("init --migrate-state", project_dir)
    )
}

pub fn drift_error_message(
    command: DriftCommand,
    existing: &BackendLock,
    configured: &BackendLock,
    project_dir: &Path,
) -> String {
    format!(
        "{}\n\n{} without first migrating the state. State migration is an\n\
         explicit, named operation:\n\n    {}\n\n\
         Or revert the `backend` block to match the lock if the change was unintended.",
        backend_drift_header(existing, configured),
        command.verb_phrase(),
        ProjectCommand::new("init --migrate-state", project_dir)
    )
}

/// Error message for a provider block that declares no `source` attribute.
/// Shared between `init` (pre-resolution check) and validation (post-load check)
/// so both surfaces report the same text.
pub fn missing_provider_source_message(name: &str) -> String {
    format!(
        "Provider '{}' has no source configured. Add `source = 'carina-rs/<name>'` for a registry provider, or `source = 'github.com/owner/repo'` for a direct GitHub source.",
        name
    )
}

/// Save the backend lock file for the current configuration.
/// Called after state is successfully written to ensure the lock
/// exists for future backend-change detection.
pub fn ensure_backend_lock<P: PlaceholderKind, B: BindingAddress>(
    base_dir: &ResolvedPath,
    backend_config: Option<&BackendConfig<P, B>>,
) -> Result<(), AppError> {
    let resolved = base_dir.clone();
    let lock_path = resolved
        .join(carina_state::backend_lock::LOCK_FILE)
        .map_err(|error| AppError::Config(error.to_string()))?;
    if lock_path.exists() {
        return Ok(());
    }
    BackendLock::for_config(backend_config)?
        .save(&resolved)
        .map_err(AppError::Backend)
}

/// Collapse an accumulated error Vec into a single `AppError`.
///
/// Panics on empty input — callers must guard with `is_empty()` first.
/// A single accumulated error passes through unchanged so variants like
/// `AppError::Config` reach callers (e.g. `run_validate`) with their
/// original kind; multiple errors are joined as one
/// `AppError::Validation` for the existing combined-message surface.
pub(crate) fn collapse_errors(errors: Vec<AppError>) -> AppError {
    if errors.len() == 1 {
        return errors.into_iter().next().unwrap();
    }
    AppError::Validation(
        errors
            .iter()
            .map(|error| crate::error::format_error_with_source_chain(error))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub(crate) fn collapse_presented_errors(errors: Vec<crate::error::PresentedAppError>) -> AppError {
    collapse_errors(
        validate::merge_function_promise_errors(errors)
            .into_iter()
            .map(|error| match error {
                crate::error::PresentedAppError::Ordinary(error) => error,
                crate::error::PresentedAppError::Conversion(error) => {
                    AppError::Validation(error.to_string())
                }
                crate::error::PresentedAppError::FunctionPromise(finding) => {
                    AppError::Validation(finding.to_string())
                }
            })
            .collect(),
    )
}

pub(crate) fn duplicate_declaration_errors(
    duplicate_declarations: &[DuplicateDeclaration],
    module_walk: &ModuleWalk,
) -> Vec<AppError> {
    let mut errors: Vec<AppError> = duplicate_declarations
        .iter()
        .map(|duplicate| AppError::Validation(duplicate.to_string()))
        .collect();
    for module in module_walk.iter() {
        let prefix = module.diagnostic_label();
        errors.extend(
            module
                .loaded()
                .duplicate_declarations
                .iter()
                .map(|duplicate| AppError::Validation(format!("{prefix}: {duplicate}"))),
        );
    }
    errors
}

/// Read-only validation results used by integration fixtures. This inventory
/// carries no file, judgement or admission authority.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug)]
pub struct ValidationInventory {
    pub resources: Vec<
        carina_core::resource::Resource<
            carina_core::resource::ModuleSource,
            carina_core::resource::ParserPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
        >,
    >,
    pub compositions: Vec<
        carina_core::resource::LiveComposition<
            carina_core::resource::ParserPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
        >,
    >,
    pub providers: Vec<
        carina_core::parser::ProviderConfig<
            carina_core::resource::ParserPlaceholder,
            carina_core::resource::AbsoluteBindingAddress,
        >,
    >,
    pub wait_bindings:
        Vec<carina_core::parser::WaitBinding<carina_core::resource::AbsoluteBindingAddress>>,
}
#[cfg(any(test, feature = "test-utils"))]
fn validation_inventory(
    canonical: carina_core::identifier::PrefixCanonicalized<
        '_,
        carina_core::parser::ModuleResolvedInferredFile,
    >,
) -> ValidationInventory {
    let read = canonical.parsed();
    ValidationInventory {
        resources: read.resources.to_vec(),
        compositions: read.compositions.to_vec(),
        providers: read.providers.to_vec(),
        wait_bindings: read.wait_bindings.to_vec(),
    }
}

/// Test-support wrapper around the non-minting validation report.
///
/// Fixtures supply directory-level uniqueness diagnostics as well as the
/// parsed file so this follows the production validation path.
#[cfg(any(test, feature = "test-utils"))]
pub fn validate_and_resolve_with_config(
    parsed: &carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    providers: &ProviderLoad,
    skip_resource_validation: bool,
    duplicate_declarations: &[DuplicateDeclaration],
) -> Result<ValidationInventory, AppError> {
    providers
        .validation_report(
            parsed,
            base_dir,
            skip_resource_validation,
            duplicate_declarations,
        )
        .into_result()
        .map(validation_inventory)
        .map_err(|errors| collapse_presented_errors(errors.into_vec()))
}

/// Human commands explicitly select this output policy for provider events.
pub(crate) fn human_provider_notices(
    color: crate::output_style::ColorMode,
) -> crate::wiring::ProviderNoticeSink {
    crate::wiring::ProviderNoticeSink::new(move |notice| {
        if matches!(
            notice,
            crate::wiring::ProviderLoadEvent::Cache(
                carina_plugin_host::WasmLoadNotice::ValidationRebuilt(_)
            )
        ) {
            log::warn!(target: "carina_plugin_host::wasm_factory", "{}", notice.render_human(color));
        } else {
            eprintln!("{}", notice.render_human(color));
        }
    })
}

/// Test-support entry point that exercises the real command-scoped provider loader.
#[cfg(any(test, feature = "test-utils"))]
pub fn validate_and_resolve_with_provider_load_for_test(
    runtime: &crate::runtime::CommandRuntime,
    parsed: &carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    skip_resource_validation: bool,
    duplicate_declarations: &[DuplicateDeclaration],
) -> Result<ValidationInventory, AppError> {
    let (providers, load_error) = ProviderLoad::load_reporting(
        runtime,
        &parsed.providers,
        base_dir,
        &mut crate::commands::human_provider_notices(runtime.color_mode()),
    )?;
    if let Some(error) = load_error {
        return Err(error);
    }
    providers
        .validation_report(
            parsed,
            base_dir,
            skip_resource_validation,
            duplicate_declarations,
        )
        .into_result()
        .map(validation_inventory)
        .map_err(|errors| collapse_presented_errors(errors.into_vec()))
}

/// Test-support collecting, non-minting validation entry point.
///
/// The `&ProviderLoad` privately owns both the factory context and
/// per-provider diagnostics used to build the report. This helper neither
/// performs another load nor exposes a context or mints a
/// [`ValidatedConfig`](crate::wiring::ValidatedConfig).
/// Production commands use the consuming validation methods on
/// [`ProviderLoad`] or the report-only loader instead.
#[cfg(any(test, feature = "test-utils"))]
pub fn validate_and_resolve_errors(
    parsed: &carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    providers: &ProviderLoad,
    skip_resource_validation: bool,
    duplicate_declarations: &[DuplicateDeclaration],
) -> Vec<AppError> {
    providers
        .validation_report(
            parsed,
            base_dir,
            skip_resource_validation,
            duplicate_declarations,
        )
        .into_errors()
}

pub(crate) enum ConfigNameResolution {
    EvaluatedOnly,
    ReadOnly,
    Paired(Box<UnresolvedConfigSnapshot>),
}

/// Internal result of the sealed validation pipeline.
///
/// The paired form is built only through [`crate::wiring::ValidationPipelineAccess`]
/// and is immediately captured by the consuming provider-load transition.
/// After that owner is minted, production code can change its resources only
/// through concrete [`crate::wiring::ValidatedConfig`] methods or consuming
/// owner transitions.
pub(crate) enum ResolvedConfig<'s> {
    Evaluated {
        parsed: Box<
            carina_core::identifier::PrefixCanonicalized<
                's,
                carina_core::parser::ModuleResolvedInferredFile,
            >,
        >,
    },
    Paired {
        resources: Box<
            ParserCanonicalResourcePair<'s, carina_core::parser::ModuleResolvedInferredExportParam>,
        >,
    },
}

impl<'s> ResolvedConfig<'s> {
    fn parsed(
        &self,
    ) -> carina_core::identifier::ModuleResolvedFileRead<
        '_,
        carina_core::parser::ModuleResolvedInferredExportParam,
    > {
        match self {
            Self::Evaluated { parsed, .. } => parsed.parsed(),
            Self::Paired { resources, .. } => resources.parsed(),
        }
    }

    fn canonicalized(
        &self,
    ) -> &carina_core::identifier::PrefixCanonicalized<
        's,
        carina_core::parser::ModuleResolvedInferredFile,
    > {
        match self {
            Self::Evaluated { parsed } => parsed,
            Self::Paired { resources } => resources.canonicalized(),
        }
    }

    fn compute_anonymous_identifiers(
        &mut self,
        ctx: &WiringContext,
        conflict_policy: carina_core::identifier::AnonymousIdentityConflictPolicy,
    ) -> Result<Vec<AppError>, AppError> {
        let providers = self.parsed().providers.to_vec();
        match self {
            Self::Evaluated { parsed, .. } => {
                let canonical_resources = parsed.canonicalize_values()?;
                Ok(compute_anonymous_identifiers_with_policy_with_ctx(
                    ctx,
                    canonical_resources,
                    &providers,
                    conflict_policy,
                ))
            }
            Self::Paired { resources, .. } => {
                compute_parser_pair_anonymous_identifiers_with_policy_with_ctx(
                    ctx,
                    resources,
                    &providers,
                    conflict_policy,
                )
            }
        }
    }
}

fn extend_secret_use_errors(
    errors: &mut Vec<AppError>,
    report: &carina_core::validation::secret_uses::SecretUseReport,
) {
    let mut seen = errors
        .iter()
        .filter_map(|error| match error {
            AppError::SecretUse(finding) => Some(finding.as_ref().clone()),
            _ => None,
        })
        .collect::<std::collections::HashSet<_>>();
    for finding in report.findings() {
        if seen.insert(finding.clone()) {
            errors.push(AppError::SecretUse(Box::new(finding.clone())));
        }
    }
}

fn extend_binding_use_errors(
    errors: &mut impl Extend<AppError>,
    report: &carina_core::validation::BindingUseReport,
) {
    errors.extend(
        report
            .resource_findings()
            .cloned()
            .map(|finding| AppError::BindingUse(Box::new(finding))),
    );
}

fn extend_module_call_errors(
    errors: &mut impl Extend<AppError>,
    findings: Vec<carina_core::validation::ModuleCallFinding>,
) {
    errors.extend(
        findings
            .into_iter()
            .map(|finding| AppError::ModuleCall(Box::new(finding))),
    );
}

fn extend_module_resolution_errors(
    errors: &mut impl Extend<AppError>,
    residuals: Vec<carina_core::module_resolver::ResidualModuleResolutionError>,
    base_dir: &ResolvedPath,
) {
    for residual in residuals {
        if let Some(error) = residual.analysis_invariant() {
            errors.extend([AppError::AnalysisInvariant(error.clone())]);
            continue;
        }
        if let Some(finding) = residual.unreported_expression_diagnostic() {
            errors.extend([AppError::ExpressionType(Box::new(finding.clone()))]);
            continue;
        }
        errors.extend([AppError::ModuleResolution(Box::new(
            crate::error::ModuleResolutionFailure::new(residual, base_dir.clone()),
        ))]);
    }
}

/// Backend checks depend on authored values, even when provider loading fails.
pub(crate) fn validate_root_backend<E: carina_core::parser::ExportParamLike>(
    tree: &carina_core::parser::AnalysisTree<
        '_,
        carina_core::resource::ParserPlaceholder,
        carina_core::resource::ParserPlaceholder,
        carina_core::parser::ParsedDeferredForPhase,
        carina_core::resource::RelativeBindingName,
        E,
    >,
) -> Vec<AppError> {
    let Some(Err(findings)) = tree.admit_backend() else {
        return Vec::new();
    };
    findings
        .into_iter()
        .map(|finding| match finding {
            LocatedBackendError::Attribute(finding) => {
                AppError::BackendAttribute(Box::new(finding))
            }
            LocatedBackendError::Unsupported(finding) => {
                AppError::UnsupportedBackend(Box::new(finding))
            }
        })
        .collect()
}

/// Recovery still checks each backend setting when the authored tree cannot seal.
fn validate_unlocated_root_backend<E>(parsed: &carina_core::parser::File<E>) -> Vec<AppError> {
    if !carina_core::validation::is_module_definition(parsed)
        && let Some(backend) = &parsed.backend
        && let Err(error) = StateBackendConfig::try_from(backend)
    {
        error
            .into_unlocated()
            .into_iter()
            .map(|error| AppError::UnlocatedBackend(Box::new(error)))
            .collect()
    } else {
        Vec::new()
    }
}

fn extend_expanded_binding_use_errors<P: carina_core::resource::PlaceholderKind>(
    errors: &mut impl Extend<AppError>,
    report: &carina_core::validation::BindingUseReport,
    compositions: &[carina_core::resource::LiveComposition<
        P,
        carina_core::resource::AbsoluteBindingAddress,
    >],
    provider_context: &carina_core::parser::ProviderContext,
) {
    extend_module_call_errors(
        errors,
        carina_core::validation::check_expanded_module_calls(
            carina_core::validation::ExpandedModuleCallCheckInput::BindingUses {
                binding_use_report: report,
                compositions,
            },
            provider_context,
        ),
    );
}

/// Validation retains its complete authored authority even when ordinary
/// diagnostics prevent producing an execution-ready configuration.
pub(crate) enum ConfigurationWarning {
    Dependency(
        carina_core::parser::Located<carina_core::validation::depends_on::DependsOnDiagnostic>,
    ),
    Provider(carina_core::parser::ParseWarning),
    Parser(carina_core::parser::ParseWarning),
}

pub(crate) struct ConfigurationValidation<T> {
    pub(crate) result: Result<T, NonEmptyValidationErrors>,
    pub(crate) authored_inputs: carina_core::input_rules::AuthoredInputs,
    pub(crate) warnings: Vec<ConfigurationWarning>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_and_resolve_errors_inner<'s>(
    access: &crate::wiring::ValidationPipelineAccess,
    parsed: carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    ctx: &'s WiringContext,
    enriched_context: &ValidationProviderCatalog,
    _load_errors: &HashMap<String, String>,
    mode: ValidationMode,
    duplicate_declarations: &[DuplicateDeclaration],
    name_resolution: ConfigNameResolution,
) -> Result<ResolvedConfig<'s>, NonEmptyValidationErrors> {
    let report = validate_and_resolve_report_inner(
        access,
        parsed,
        base_dir,
        ctx,
        enriched_context,
        _load_errors,
        mode,
        duplicate_declarations,
        name_resolution,
    );
    access.publish_warnings(|| {
        for warning in report.warnings {
            match warning {
                ConfigurationWarning::Dependency(warning) => eprintln!("warning: {warning}"),
                ConfigurationWarning::Provider(warning) => {
                    crate::commands::validate::print_provider_type_warning(&warning)
                }
                ConfigurationWarning::Parser(_) => {}
            }
        }
    });
    report.result
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_and_resolve_report_inner<'s>(
    access: &crate::wiring::ValidationPipelineAccess,
    parsed: carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    ctx: &'s WiringContext,
    enriched_context: &ValidationProviderCatalog,
    _load_errors: &HashMap<String, String>,
    mode: ValidationMode,
    duplicate_declarations: &[DuplicateDeclaration],
    name_resolution: ConfigNameResolution,
) -> ConfigurationValidation<ResolvedConfig<'s>> {
    let mut warnings = Vec::new();
    let mut directive_errors = Vec::new();
    let mut secret_use_errors = Vec::new();
    let mut authored_inputs = carina_core::input_rules::AuthoredInputs::for_directory_in_session(
        &parsed,
        enriched_context,
    );
    let mut validation = carina_core::validation::ConversionValidation::for_directory(&parsed);
    let result = validate_and_resolve_configuration(
        access,
        parsed,
        base_dir,
        ctx,
        enriched_context,
        _load_errors,
        duplicate_declarations,
        mode,
        name_resolution,
        &mut authored_inputs,
        &mut warnings,
        &mut validation,
        &mut directive_errors,
        &mut secret_use_errors,
    );
    // Directive and secret-use findings are independent of value/type validation.
    // Merge them after that pass so neither hides other findings through an early return.
    validation.extend(directive_errors);
    validation.extend(secret_use_errors);
    let errors = validation
        .complete()
        .into_presented()
        .into_iter()
        .map(|finding| crate::error::PresentedAppError::from_presented(finding, |error| error))
        .collect::<Vec<_>>();
    let result = match result {
        Ok(config) => match NonEmptyValidationErrors::from_presented(errors) {
            Ok(errors) => Err(errors),
            Err(_empty) => Ok(config),
        },
        Err(ValidationStopped(_failure)) => Err(NonEmptyValidationErrors::from_presented(errors)
            .expect("ordinary stop retains a finding")),
    };
    ConfigurationValidation {
        result,
        authored_inputs,
        warnings,
    }
}

struct ValidationStopped(carina_core::validation::OrdinaryFailure);
impl ValidationStopped {
    fn existing(errors: &mut carina_core::validation::ConversionValidation<AppError>) -> Self {
        let failure = match errors.ordinary_failure() {
            Some(failure) => failure,
            None => errors.fail(AppError::Provider(
                carina_core::provider::HostError::internal(
                    "bug in carina: validation stopped without an ordinary failure",
                ),
            )),
        };
        Self(failure)
    }
}

fn complete_function_promises<E, D, B: BindingAddress>(
    _validation: &FullValidation,
    file: &carina_core::parser::File<
        E,
        carina_core::resource::ParserPlaceholder,
        carina_core::resource::ParserPlaceholder,
        D,
        B,
    >,
    upstream: &carina_core::upstream_exports::UpstreamExports<B>,
    ctx: &WiringContext,
    context: &ValidationProviderCatalog,
    signatures: &module_resolver::ResolvedModuleSignatures,
) -> Vec<carina_core::parser::Located<carina_core::parser::retained::FunctionTypePromise>>
where
    E: Clone + carina_core::parser::ExportParamLike<carina_core::resource::ParserPlaceholder, B>,
    D: Clone
        + carina_core::parser::DeferredForPhaseTraversal<
            carina_core::resource::ParserPlaceholder,
            carina_core::resource::ParserPlaceholder,
            B,
        >,
{
    let configuration = carina_core::config_loader::load_buffer_configuration(
        file,
        ctx.schemas(),
        context.catalog(),
        carina_core::upstream_exports::UpstreamTypeSource::Available(upstream),
    );
    if !configuration.judged().has_user_functions() {
        return Vec::new();
    }
    let bindings = carina_core::binding_index::BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(
        file, ctx.schemas(), Some(upstream), signatures, context,
    );
    configuration
        .judged()
        .function_type_promise_findings(&bindings)
}

#[allow(clippy::too_many_arguments)]
fn validate_and_resolve_configuration<'s>(
    access: &crate::wiring::ValidationPipelineAccess,
    mut parsed: carina_core::config_loader::InferredRootDirectory,
    base_dir: &ResolvedPath,
    ctx: &'s WiringContext,
    enriched_context: &ValidationProviderCatalog,
    _load_errors: &HashMap<String, String>,
    duplicate_declarations: &[DuplicateDeclaration],
    mode: ValidationMode,
    name_resolution: ConfigNameResolution,
    authored_inputs: &mut carina_core::input_rules::AuthoredInputs,
    warnings: &mut Vec<ConfigurationWarning>,
    validation: &mut carina_core::validation::ConversionValidation<AppError>,
    directive_errors: &mut Vec<AppError>,
    secret_use_errors: &mut Vec<AppError>,
) -> Result<ResolvedConfig<'s>, ValidationStopped> {
    if let Err(error) = parsed.admit_provider_secret_sources(enriched_context.catalog()) {
        validation.push(AppError::Parse(Box::new(error)));
        return Err(ValidationStopped::existing(validation));
    }
    let initial_warning_count = parsed.warnings.len();
    let resolved_base = base_dir.clone();
    let base_dir = &resolved_base;
    // Binding-use and directive syntax validation are readiness invariants, not a
    // resource-validation preference. Keep the recursive module snapshots
    // available even on destroy/state recovery paths; the later optional
    // policy checks remain gated by the validation mode.
    let module_walk = ModuleWalk::load(
        parsed.parsed(),
        base_dir,
        &enriched_context.catalog().environment,
        ctx.schemas(),
    );
    for metadata in std::iter::once(&parsed.parser_binding_metadata).chain(
        module_walk
            .iter()
            .map(|module| &module.loaded().parsed().parser_binding_metadata),
    ) {
        directive_errors.extend(
            carina_core::validation::resource_directive_findings(metadata)
                .iter()
                .cloned()
                .map(|finding| AppError::ResourceDirective(Box::new(finding))),
        );
    }

    let errors = validation;
    if mode.checks_resources() {
        errors.extend(
            carina_core::parser::check_identifier_scope(parsed.parsed())
                .into_iter()
                .map(|error| AppError::Parse(Box::new(error))),
        );
    }
    if mode.checks_resources() {
        match carina_core::parser::AnalysisTree::try_from_file(parsed.parsed()) {
            Ok(tree) => errors.extend(
                carina_core::parser::check_provider_instance_routing(&tree)
                    .into_iter()
                    .map(|diagnostic| AppError::ProviderRouting(Box::new(diagnostic))),
            ),
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                return Err(ValidationStopped::existing(errors));
            }
        }
    }

    if mode.checks_resources() {
        errors.extend(duplicate_declaration_errors(
            duplicate_declarations,
            &module_walk,
        ));
    }

    if mode.checks_resources() {
        #[cfg(test)]
        tests::EXPORT_INFERENCE_RETRIES.set(tests::EXPORT_INFERENCE_RETRIES.get() + 1);
        let schema_checked_exports = match parsed.retry_unchecked_export_inference(
            ctx.loaded_provider_schemas(),
            enriched_context.catalog(),
        ) {
            Ok(checked) => checked,
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                return Err(ValidationStopped::existing(errors));
            }
        };
        errors.extend(
            carina_core::validation::inference::attached_inference_failures(schema_checked_exports)
                .map(|failure| AppError::Validation(failure.to_string())),
        );
    }

    // Export inference refreshes retained judgements. Share a post-retry tree
    // between backend admission and the remaining analysis consumers.
    let analysis = parsed.analysis();

    // A backend in a module-definition directory is the structural error: the
    // backend is misplaced, so do not also classify the module's arguments as
    // misplaced root declarations. Provider + arguments retains the existing
    // root-arguments rule (#2198).
    // An analysis Err is reported below as AnalysisInvariant / ValidationStopped.
    if let Err(msg) = carina_core::validation::validate_no_backend_in_module(parsed.parsed()) {
        errors.push(AppError::Validation(msg));
    } else if let Ok(tree) = &analysis
        && let Err(msg) = carina_core::validation::validate_no_arguments_in_root(tree.tree())
    {
        errors.push(AppError::Validation(msg));
    }

    errors.extend(access.check_provider_configuration(ctx, parsed.parsed()));

    let analysis = match analysis {
        Ok(analysis) => analysis,
        Err(error) => {
            errors.extend(validate_unlocated_root_backend(parsed.parsed()));
            errors.push(AppError::AnalysisInvariant(error));
            return Err(ValidationStopped::existing(errors));
        }
    };
    errors.extend(validate_root_backend(analysis.tree()));

    // The catalog retains the schemas available in `ctx`, including explicit
    // unavailable owners when provider loading is skipped.

    // carina#3239: reject `arguments { foo: TotallyMadeUpType }`-shaped
    // unknown bare custom-type names in the root parse. The root
    // config was parsed up in `load_configuration_with_config` with
    // the bootstrap `ProviderCustomTypes::Unloaded` context — schemas had
    // not been collected yet, so the parser-side loaded-state gate
    // could not fire there. This post-parse resolver re-applies the same
    // predicate against the now-enriched context, closing the
    // standalone-module-validate path so a typo or renamed-then-
    // removed type cannot ride into apply. The recursive module-call checker
    // below runs this same typed resolver over every imported module.
    let mut root_type_resolution_findings = Vec::new();
    let (type_resolved, type_resolution) = analysis.resolve_type_exprs_report(enriched_context);
    parsed = type_resolved;
    let resolved_argument_types = type_resolution.resolved_argument_types().clone();
    for diagnostic in type_resolution.into_diagnostics() {
        root_type_resolution_findings
            .push(carina_core::validation::ModuleCallFinding::from_type_resolution(diagnostic));
    }
    extend_module_call_errors(errors, root_type_resolution_findings);
    // Discover root upstream types once. Source judgements own expression
    // findings; the final resource admission owns slot findings. Expansion
    // only rebases the root discovery because modules cannot declare upstreams.
    let (pre_expansion_upstream_exports, upstream_resolve_errors) = if mode.checks_resources() {
        let tree = match carina_core::parser::AnalysisTree::try_from_file(parsed.parsed()) {
            Ok(tree) => tree,
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                return Err(ValidationStopped::existing(errors));
            }
        };
        match carina_core::upstream_exports::resolve_upstream_exports_report(
            base_dir,
            &tree,
            enriched_context,
            Some(ctx.schemas()),
        ) {
            Ok(resolved) => resolved,
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                return Err(ValidationStopped::existing(errors));
            }
        }
    } else {
        (Default::default(), Vec::new())
    };
    let pre_expansion_upstream_types = || {
        if mode.checks_resources() {
            carina_core::upstream_exports::UpstreamTypeSource::Available(
                &pre_expansion_upstream_exports,
            )
        } else {
            carina_core::upstream_exports::UpstreamTypeSource::Unavailable
        }
    };
    let configuration = carina_core::config_loader::load_buffer_configuration(
        parsed.parsed(),
        ctx.schemas(),
        enriched_context.catalog(),
        pre_expansion_upstream_types(),
    );
    let expression_report = configuration.judged().report();
    extend_secret_use_errors(secret_use_errors, configuration.judged().secret_uses());
    let declaration_findings = match expression_report.slot_admission() {
        Ok(report) => report.findings(),
        Err(_) => expression_report.inference_findings(),
    };
    errors.extend(
        declaration_findings
            .iter()
            .cloned()
            .map(|finding| AppError::ExpressionType(Box::new(finding))),
    );
    if let Err(error) = parsed.resolve_resource_refs_in_session(enriched_context) {
        errors.push(AppError::AnalysisResolution(Box::new(error)));
    }
    if let ValidationMode::Full(full) = mode {
        let mut module_warnings = Vec::new();
        validate_module_internal_ref_types(
            &full,
            ctx,
            &module_walk,
            enriched_context,
            &mut module_warnings,
            errors,
        );
        warnings.extend(
            module_warnings
                .into_iter()
                .map(ConfigurationWarning::Provider),
        );
    }

    // Load root module signatures once. The core module-call checker consumes
    // them for every authored boundary; expansion retains only defensive
    // backstops for callers that bypass validation.
    let imported_module_signatures = module_resolver::load_resolved_module_signatures(
        parsed.parsed(),
        base_dir,
        enriched_context.catalog(),
    );

    // Consume caller-authored uses before the shared module-call checker or
    // expansion can turn a typed pending slot into a secondary missing-
    // argument error. This authority is mandatory even for destroy/state
    // recovery paths: skipping provider resource checks cannot mint validation
    // readiness.
    let binding_configuration = carina_core::config_loader::load_buffer_configuration(
        parsed.parsed(),
        ctx.schemas(),
        enriched_context.catalog(),
        pre_expansion_upstream_types(),
    );
    let binding_use_report = carina_core::validation::check_bare_binding_uses(
        &enriched_context.type_context(binding_configuration.judged(), &imported_module_signatures),
    );
    extend_binding_use_errors(errors, &binding_use_report);
    for module in module_walk.iter() {
        let module_parsed = module.loaded().parsed();
        let module_signatures = module_resolver::load_resolved_module_signatures(
            module_parsed,
            module.module_path(),
            enriched_context.catalog(),
        );
        let configuration = carina_core::config_loader::load_buffer_configuration(
            module_parsed,
            ctx.schemas(),
            enriched_context.catalog(),
            carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        extend_secret_use_errors(secret_use_errors, configuration.judged().secret_uses());
        let report = carina_core::validation::check_bare_binding_uses(
            &enriched_context.type_context(configuration.judged(), &module_signatures),
        );
        extend_binding_use_errors(errors, &report);
    }

    let authored_module_call_findings = {
        let module_call_bindings =
            carina_core::binding_index::BindingIndex::from_parsed_with_upstream_exports_and_module_signatures_in_session(
                parsed.parsed(), ctx.schemas(), mode.checks_resources().then_some(&pre_expansion_upstream_exports), &imported_module_signatures, enriched_context,
            );
        let reference_checks = if !mode.checks_resources() {
            carina_core::validation::ModuleCallReferenceChecks::Skipped
        } else {
            carina_core::validation::ModuleCallReferenceChecks::Enabled
        };
        carina_core::validation::check_module_calls(carina_core::validation::ModuleCallCheckInput {
            authored: parsed.parsed(),
            semantic: Some(binding_configuration.parsed()),
            base_dir: Some(base_dir),
            imported_signatures: &imported_module_signatures,
            provider_context: enriched_context,
            schemas: ctx.schemas(),
            binding_use_report: &binding_use_report,
            bindings: &module_call_bindings,
            reference_checks,
        })
        .map(|findings| match mode {
            ValidationMode::Full(full) => crate::wiring::complete_boundary_findings(
                &full,
                findings,
                errors,
                carina_core::validation::FindingSubject::Root,
            ),
            ValidationMode::Recovery => {
                findings.into_validation(errors, carina_core::validation::FindingSubject::Root)
            }
        })
    };

    let authored_module_call_findings = match authored_module_call_findings {
        Ok(findings) => findings,
        Err(error) => {
            errors.push(AppError::AnalysisInvariant(error));
            return Err(ValidationStopped::existing(errors));
        }
    };

    // User-facing checks for root-owned blocks inside modules run on the
    // recursive module walk so validate/plan/apply can collect path-prefixed
    // findings alongside other validation errors. As with the duplicate
    // checks established in #3711, the directory unit includes every imported
    // nested module, even when that import is never called. The ordinary-error
    // path collects expanded secret-use/placement findings but does not also emit the
    // resolver's expansion-phase backstops. Destroy and state refresh use
    // recovery mode, bypass this walk, and rely on those backstops while still
    // expanding modules.
    if mode.checks_resources() {
        errors.extend(validate_no_provider_in_modules(&module_walk));
        errors.extend(validate_no_state_blocks_in_modules(&module_walk));
        errors.extend(validate_no_backend_in_modules(&module_walk));
        errors.extend(validate_no_upstream_states_in_modules(&module_walk));
        errors.extend(validate_no_exports_in_modules(&module_walk));
    }

    // Independent root failures still collect expanded secret-use findings. The
    // resolver and its conversion channel are consumed once on either path.
    let had_ordinary_failure = errors.ordinary_failure().is_some();
    if had_ordinary_failure {
        // Dependency diagnostics are independent of unrelated argument-type
        // failures. The per-argument report preserves every sound result even
        // when expansion cannot proceed to the final graph check.
        if mode.checks_resources() {
            // Resolution mutated the authored input. Seal this stage only on
            // the early-error path; success uses the shared expanded tree.
            match carina_core::parser::AnalysisTree::try_from_file(parsed.parsed()) {
                Ok(tree) => {
                    for finding in carina_core::validation::depends_on::validate_depends_on(
                        &tree,
                        &resolved_argument_types,
                    ) {
                        match finding.severity {
                            carina_core::validation::depends_on::Severity::Error => {
                                errors.push(AppError::DependsOn(Box::new(finding)))
                            }
                            carina_core::validation::depends_on::Severity::Warning => {
                                warnings.push(ConfigurationWarning::Dependency(finding))
                            }
                        }
                    }
                }
                Err(error) => errors.push(AppError::AnalysisInvariant(error)),
            }
        }
    }

    let module_resolution = module_resolver::resolve_modules_with_diagnostics(
        &parsed,
        base_dir,
        enriched_context,
        ctx.schemas(),
        &authored_module_call_findings,
        pre_expansion_upstream_types(),
    );
    let module_resolution = module_resolution.into_validation(errors);
    let upstream_exports = carina_core::upstream_exports::expand_root_upstream_exports(
        &pre_expansion_upstream_exports,
    );
    let expanded_upstream_types = || {
        if mode.checks_resources() {
            carina_core::upstream_exports::UpstreamTypeSource::Available(&upstream_exports)
        } else {
            carina_core::upstream_exports::UpstreamTypeSource::Unavailable
        }
    };
    if let module_resolver::ModuleResolutionDiagnosticResult::Expanded { graph } =
        &module_resolution
    {
        let configuration = carina_core::config_loader::load_buffer_configuration(
            graph,
            ctx.schemas(),
            enriched_context.catalog(),
            expanded_upstream_types(),
        );
        extend_secret_use_errors(secret_use_errors, configuration.judged().secret_uses());
        errors.include_file(graph);
    }
    // The completed module graph (or the complete root index on failure) owns
    // promise diagnostics in full validation. Recovery never receives the
    // capability needed to run this pass. Findings cannot stop validation.
    if let ValidationMode::Full(full) = mode {
        let promises = match &module_resolution {
            module_resolver::ModuleResolutionDiagnosticResult::Expanded { graph } => {
                complete_function_promises(
                    &full,
                    graph,
                    &upstream_exports,
                    ctx,
                    enriched_context,
                    &imported_module_signatures,
                )
            }
            _ => complete_function_promises(
                &full,
                parsed.parsed(),
                &pre_expansion_upstream_exports,
                ctx,
                enriched_context,
                &imported_module_signatures,
            ),
        };
        errors.include_function_promises(promises);
    }
    if had_ordinary_failure {
        extend_module_call_errors(errors, authored_module_call_findings);
        return Err(ValidationStopped::existing(errors));
    }
    let mut parsed = match module_resolution {
        module_resolver::ModuleResolutionDiagnosticResult::Expanded { graph } => {
            *authored_inputs = graph
                .authored_inputs()
                .map_err(|error| {
                    ValidationStopped(
                        errors.replace_ordinary_error(AppError::Provider(error.into())),
                    )
                })?
                .clone();
            extend_module_call_errors(errors, authored_module_call_findings);
            if errors.ordinary_failure().is_some() {
                return Err(ValidationStopped::existing(errors));
            }
            *graph
        }
        module_resolver::ModuleResolutionDiagnosticResult::ConstraintFailed {
            findings: constraint_findings,
            errors: residuals,
        } => {
            let findings = carina_core::validation::merge_module_call_findings([
                authored_module_call_findings,
                constraint_findings,
            ]);
            let has_uncovered_residual = !residuals.is_empty();
            extend_module_call_errors(errors, findings);
            if has_uncovered_residual {
                errors.extend(validate_module_attribute_refs_after_expansion_failure(
                    ctx,
                    &module_walk,
                    enriched_context,
                ));
            }
            extend_module_resolution_errors(errors, residuals, base_dir);
            return Err(ValidationStopped::existing(errors));
        }
        module_resolver::ModuleResolutionDiagnosticResult::Unowned { errors: residuals } => {
            let findings = authored_module_call_findings;
            let has_uncovered_residual = !residuals.is_empty();
            extend_module_call_errors(errors, findings);
            if has_uncovered_residual {
                errors.extend(validate_module_attribute_refs_after_expansion_failure(
                    ctx,
                    &module_walk,
                    enriched_context,
                ));
            }
            extend_module_resolution_errors(errors, residuals, base_dir);
            return Err(ValidationStopped::existing(errors));
        }
    };

    warnings.extend(
        parsed
            .warnings
            .iter()
            .skip(initial_warning_count)
            .cloned()
            .map(ConfigurationWarning::Parser),
    );

    // Module expansion produces composition resources for module-call
    // bindings (`carina-core/src/module_resolver/expander.rs`). Resolve
    // deferred provider attributes that reference those bindings
    // (`default_tags = mod.tags`), then finalize so the resolved values
    // are promoted into the typed `default_tags` field. See #2717.
    if !matches!(&name_resolution, ConfigNameResolution::ReadOnly) {
        if let Err(e) = carina_core::parser::resolve_expanded_provider_unresolved_attributes(
            &mut parsed,
            enriched_context.catalog(),
        ) {
            errors.push(AppError::Config(format!(
                "Provider attribute resolution error: {}",
                e
            )));
            return Err(ValidationStopped::existing(errors));
        }
        if let Err(e) = carina_core::parser::finalize_provider_configs(&mut parsed) {
            errors.push(AppError::Config(format!("Finalize error: {}", e)));
            return Err(ValidationStopped::existing(errors));
        }
    }

    // Default-tag knownness uses the final composition graph, so a known
    // module export is available to the same resolver as a local resource.
    let upstream = parsed
        .upstream_states
        .iter()
        .map(|upstream| upstream.binding.as_str().to_owned())
        .collect();
    // Read/delete validation retains the authored defaults without demanding
    // them. Only its distinct provider-config route may omit those inputs.
    if !matches!(&name_resolution, ConfigNameResolution::ReadOnly)
        && let Err(error) =
            carina_core::parser::ResolvedProviderConfigs::validate_default_tag_knownness(
                &parsed.providers,
                &upstream,
                &carina_core::binding_index::ResolvedBindings::for_expanded_validation(&parsed),
                enriched_context,
            )
    {
        errors.extend(
            error
                .into_findings()
                .into_iter()
                .map(|error| AppError::ProviderConfigInvariant(Box::new(error))),
        );
    }

    // Expansion carries module-internal side data in parallel with each
    // expanded resource and remaps its owner. Re-run the report-only form of
    // the same authority over that final graph. The wiring transition later
    // consumes this exact file through `resolve_bare_binding_uses`; both calls
    // use the same mandatory provider context.
    let configuration = carina_core::config_loader::load_buffer_configuration(
        &parsed,
        ctx.schemas(),
        enriched_context.catalog(),
        expanded_upstream_types(),
    );
    let binding_use_report = carina_core::validation::check_expanded_bare_binding_uses(
        &enriched_context.type_context(configuration.judged(), &imported_module_signatures),
    );
    extend_binding_use_errors(errors, &binding_use_report);
    extend_expanded_binding_use_errors(
        errors,
        &binding_use_report,
        &parsed.compositions,
        enriched_context.catalog(),
    );
    if !binding_use_report.is_ready() {
        return Err(ValidationStopped::existing(errors));
    }

    // Resolve names (let bindings -> resource names) — must succeed
    // before per-resource schema checks can look up the renamed
    // attributes, so its failures gate the remaining pipeline.
    let mut resolved_config = match name_resolution {
        ConfigNameResolution::EvaluatedOnly | ConfigNameResolution::ReadOnly => {
            match resolve_file_names_with_ctx(ctx, parsed) {
                Ok(parsed) => ResolvedConfig::Evaluated {
                    parsed: Box::new(parsed),
                },
                Err(name_errors) => {
                    errors.extend(name_errors);
                    return Err(ValidationStopped::existing(errors));
                }
            }
        }
        ConfigNameResolution::Paired(unresolved) => {
            match access.resolve_config_names(ctx, parsed, *unresolved) {
                Ok(resources) => ResolvedConfig::Paired {
                    resources: Box::new(resources),
                },
                Err(name_errors) => {
                    errors.extend(name_errors);
                    return Err(ValidationStopped::existing(errors));
                }
            }
        }
    };
    let parsed = resolved_config.parsed();

    // This is the sole parser-placeholder boundary. Standalone module
    // definitions intentionally retain typed module-argument slots until a
    // caller expands them; root configurations must be fully expanded.
    let placeholder_boundary = if parsed.is_module_definition() {
        carina_core::parser::ParserPlaceholderBoundary::ModuleDefinition
    } else {
        carina_core::parser::ParserPlaceholderBoundary::ExpandedFile
    };
    let directive_errors =
        parsed.directive_resolution_errors(placeholder_boundary, enriched_context.catalog());
    match directive_errors {
        Ok(directive_errors) => {
            for error in directive_errors {
                errors.push(AppError::from(carina_core::resource::ExpansionError::from(
                    error,
                )));
            }
        }
        Err(error) => errors.push(AppError::from(carina_core::resource::ExpansionError::from(
            error,
        ))),
    }
    if let Err(leftovers) = parsed.validate_expansion_boundary(placeholder_boundary) {
        errors.extend(leftovers.into_errors().into_iter().map(AppError::from));
        return Err(ValidationStopped::existing(errors));
    }

    let expanded_analysis = if mode.checks_resources() {
        let analysis = match parsed.analysis_tree() {
            Ok(tree) => tree,
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                return Err(ValidationStopped::existing(errors));
            }
        };

        Some(analysis)
    } else {
        None
    };
    let bindings = parsed.binding_index_in_session(
        Some(&upstream_exports),
        &imported_module_signatures,
        enriched_context,
    );
    if let Err(ref_errors) = carina_core::validation::validate_export_param_ref_types_with_bindings(
        parsed.export_params,
        &bindings,
    ) {
        errors.extend(ref_errors.into_iter().map(AppError::from));
    }

    if let Some(analysis) = &expanded_analysis {
        for finding in carina_core::validation::depends_on::validate_depends_on(
            analysis,
            &resolved_argument_types,
        ) {
            match finding.severity {
                carina_core::validation::depends_on::Severity::Error => {
                    errors.push(AppError::DependsOn(Box::new(finding)))
                }
                carina_core::validation::depends_on::Severity::Warning => {
                    warnings.push(ConfigurationWarning::Dependency(finding))
                }
            }
        }
        errors.extend(validate_wait_bindings_with_ctx(ctx, analysis));
        errors.extend(validate_deferred_populate_refs_with_ctx(ctx, analysis));
        errors.extend(
            upstream_resolve_errors
                .iter()
                .cloned()
                .map(|error| AppError::UpstreamResolution(Box::new(error))),
        );

        // Iterable shape findings belong to the upstream occurrence and must
        // survive an independent slot failure in the same body.
        errors.extend(
            carina_core::upstream_exports::check_upstream_state_for_iterable_shapes(
                analysis,
                &carina_core::upstream_exports::UpstreamReferenceTypes::for_analysis(
                    analysis,
                    &upstream_exports,
                ),
            )
            .into_iter()
            .map(|finding| {
                AppError::UpstreamReference(Box::new(
                    crate::error::UpstreamReferenceFailure::Iterable(finding),
                ))
            }),
        );

        let export_value_bindings = parsed.resolved_bindings();
        let checked_export_values = carina_core::validation::check_export_values_for_validation(
            parsed.export_params,
            &export_value_bindings,
            enriched_context,
        )
        .into_validation(errors, carina_core::validation::FindingSubject::Root);
        // Expansion-only boundary checks consume the final composition graph
        // without reloading the authored module walk.
        extend_module_call_errors(
            errors,
            carina_core::validation::check_expanded_module_calls(
                carina_core::validation::ExpandedModuleCallCheckInput::References {
                    compositions: parsed.compositions,
                    bindings: &bindings,
                },
                enriched_context.catalog(),
            ),
        );
        let configuration = resolved_config.canonicalized().judge(
            enriched_context.catalog(),
            carina_core::upstream_exports::UpstreamTypeSource::Available(&upstream_exports),
        );
        let admission_warnings = crate::wiring::resource_admission_report_in_run(
            ctx,
            configuration.judged(),
            &bindings,
            errors,
        );
        warnings.extend(
            admission_warnings
                .into_iter()
                .map(ConfigurationWarning::Provider),
        );
        errors.extend(
            carina_core::validation::attribute_param_ref_findings(
                parsed.attribute_params,
                &bindings,
            )
            .into_iter()
            .map(|finding| AppError::ParameterReference {
                prefix: None,
                finding: Box::new(finding),
            }),
        );
        let attribute_findings = carina_core::validation::attribute_value_findings(
            parsed.attribute_params,
            enriched_context,
        );
        let attribute_findings = match mode {
            ValidationMode::Full(full) => crate::wiring::complete_boundary_findings(
                &full,
                attribute_findings,
                errors,
                carina_core::validation::FindingSubject::Root,
            ),
            ValidationMode::Recovery => attribute_findings
                .into_validation(errors, carina_core::validation::FindingSubject::Root),
        };
        errors.extend(
            attribute_findings
                .into_iter()
                .map(|finding| AppError::ParameterValue {
                    prefix: None,
                    finding: Box::new(finding),
                }),
        );
        if let Err(findings) = checked_export_values {
            errors.extend(
                findings
                    .into_iter()
                    .map(|finding| AppError::ParameterValue {
                        prefix: None,
                        finding: Box::new(finding),
                    }),
            );
        }
        if errors.ordinary_failure().is_some() {
            return Err(ValidationStopped::existing(errors));
        }
    }

    let identity_conflict_policy = if !mode.checks_resources() {
        carina_core::identifier::AnonymousIdentityConflictPolicy::RepresentabilityOnly
    } else {
        carina_core::identifier::AnonymousIdentityConflictPolicy::RejectAttributeDerived
    };
    match resolved_config.compute_anonymous_identifiers(ctx, identity_conflict_policy) {
        Ok(identifier_errors) => errors.extend(identifier_errors),
        Err(error) => errors.push(error),
    }
    let parsed = resolved_config.parsed();

    // Identity assignment and move-target validation are independent
    // diagnostics. Run both before stopping so one validation pass reports
    // every repair the operator must make.
    errors.extend(
        carina_core::identifier::check_legacy_loop_move_targets(
            parsed.state_blocks,
            parsed.resources,
        )
        .into_iter()
        .map(|error| AppError::AnonymousIdentity(error.into())),
    );
    if mode.checks_resources() {
        errors.extend(
            carina_core::state_block_destination::check_state_block_destinations(
                parsed.state_blocks,
                parsed.resources,
                parsed.deferred_for_expressions(),
            )
            .into_iter()
            .map(AppError::from),
        );
    }
    // Downstream plan code assumes every resource has a stable id, so any
    // identity or move-target error must stop the pipeline here.
    if errors.ordinary_failure().is_some() {
        return Err(ValidationStopped::existing(errors));
    }

    // Reject references to `upstream_state` fields that the upstream's
    // `exports { }` block does not declare. Gated like the other
    // validations above so `destroy` / `state` in recovery mode can still run
    // when an upstream has drifted — those commands are the recovery path for
    // exactly that situation. No state I/O: we parse the upstream's `.crn` files
    // directly.
    if mode.checks_resources() {
        // Identity assignment mutates the parsed resources. Seal their final
        // view only after the identity and move-target gate has succeeded.
        let analysis = match parsed.analysis_tree() {
            Ok(tree) => tree,
            Err(error) => {
                errors.push(AppError::AnalysisInvariant(error));
                return Err(ValidationStopped::existing(errors));
            }
        };
        let field_errors =
            carina_core::upstream_exports::check_upstream_state_untyped_field_references(
                &analysis,
                &upstream_exports,
            );
        // #1894 follow-up: cross-directory attribute-access shape check.
        // Catches `orgs.account.bad_field` / `orgs.list_field.foo` where
        // the downstream's `.field` chain doesn't fit the upstream's
        // declared `TypeExpr`.
        let attribute_access_errors =
            carina_core::upstream_exports::check_upstream_state_attribute_access_shape_fallbacks(
                &analysis,
                &carina_core::upstream_exports::UpstreamReferenceTypes::for_analysis(
                    &analysis,
                    &upstream_exports,
                ),
            );
        let subscript_errors = carina_core::upstream_exports::check_upstream_state_subscript_shapes(
            &analysis,
            &carina_core::upstream_exports::UpstreamReferenceTypes::for_analysis(
                &analysis,
                &upstream_exports,
            ),
        );
        use crate::error::UpstreamReferenceFailure;
        errors.extend(
            field_errors
                .into_iter()
                .map(UpstreamReferenceFailure::Field)
                .chain(
                    attribute_access_errors
                        .into_iter()
                        .map(UpstreamReferenceFailure::Attribute),
                )
                .chain(
                    subscript_errors
                        .into_iter()
                        .map(UpstreamReferenceFailure::Subscript),
                )
                .map(|error| AppError::UpstreamReference(Box::new(error))),
        );
    }

    if errors.ordinary_failure().is_none() {
        Ok(resolved_config)
    } else {
        Err(ValidationStopped::existing(errors))
    }
}

/// Split the newline-joined error strings that `carina_core::validation::*`
/// helpers return into individual `AppError::Validation` entries. Command and
/// wiring validation paths share this renderer so multi-error results retain
/// identical splitting behavior.
pub(crate) trait ValidationMessages {
    fn validation_errors(&self) -> Vec<AppError>;
}
impl ValidationMessages for str {
    fn validation_errors(&self) -> Vec<AppError> {
        self.split('\n')
            .filter(|s| !s.is_empty())
            .map(|s| AppError::Validation(s.to_string()))
            .collect()
    }
}
impl ValidationMessages for String {
    fn validation_errors(&self) -> Vec<AppError> {
        self.as_str().validation_errors()
    }
}
pub(crate) fn split_validation_message(
    joined: &(impl ValidationMessages + ?Sized),
) -> Vec<AppError> {
    joined.validation_errors()
}

#[cfg(test)]
mod tests {
    use super::*;
    use carina_core::parser::ProviderConfig;
    use carina_core::resource::{ConcreteValue, Value};
    use indexmap::IndexMap;
    use std::collections::HashMap;

    thread_local! {
        pub(super) static EXPORT_INFERENCE_RETRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    type ValidateAndResolveErrors =
        for<'s> fn(
            &crate::wiring::ValidationPipelineAccess,
            carina_core::config_loader::InferredRootDirectory,
            &ResolvedPath,
            &'s WiringContext,
            &ValidationProviderCatalog,
            &HashMap<String, String>,
            ValidationMode,
            &[DuplicateDeclaration],
            ConfigNameResolution,
        ) -> Result<ResolvedConfig<'s>, crate::wiring::NonEmptyValidationErrors>;

    #[test]
    fn validate_and_resolve_failure_type_is_non_empty() {
        let _: ValidateAndResolveErrors = validate_and_resolve_errors_inner;
    }

    fn s3_backend_config(bucket: &str, region: &str) -> BackendConfig {
        let mut attributes = HashMap::new();
        attributes.insert(
            "bucket".to_string(),
            Value::Concrete(ConcreteValue::String(bucket.to_string().into())),
        );
        attributes.insert(
            "key".to_string(),
            Value::Concrete(ConcreteValue::String("state.json".into())),
        );
        attributes.insert(
            "region".to_string(),
            Value::Concrete(ConcreteValue::String(region.to_string().into())),
        );
        BackendConfig {
            backend_type: "s3".to_string(),
            attributes: (attributes).try_into().unwrap(),
            attribute_spans: Default::default(),
        }
    }

    fn local_backend_config(path: &str) -> BackendConfig {
        let mut attributes = HashMap::new();
        attributes.insert(
            "path".to_string(),
            Value::Concrete(ConcreteValue::String(path.to_string().into())),
        );
        BackendConfig {
            backend_type: "local".to_string(),
            attributes: (attributes).try_into().unwrap(),
            attribute_spans: Default::default(),
        }
    }

    mod inspect_backend_drift {
        use super::*;

        #[test]
        fn inspect_returns_fresh_when_no_lock() {
            let tmp = tempfile::tempdir().unwrap();
            let config = s3_backend_config("my-bucket", "us-east-1");

            let status = crate::commands::inspect_backend_drift(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                Some(&config),
            )
            .unwrap();

            assert_eq!(status, BackendDriftStatus::Fresh);
        }

        #[test]
        fn inspect_returns_unchanged_when_config_matches_lock() {
            let tmp = tempfile::tempdir().unwrap();
            let config = s3_backend_config("my-bucket", "us-east-1");
            ensure_backend_lock(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                Some(&config),
            )
            .unwrap();

            let status = crate::commands::inspect_backend_drift(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                Some(&config),
            )
            .unwrap();

            assert_eq!(status, BackendDriftStatus::Unchanged);
        }

        #[test]
        fn inspect_returns_drifted_when_config_differs() {
            let tmp = tempfile::tempdir().unwrap();
            let old = s3_backend_config("old-bucket", "us-east-1");
            let new = s3_backend_config("new-bucket", "us-east-1");
            ensure_backend_lock(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                Some(&old),
            )
            .unwrap();

            let status = crate::commands::inspect_backend_drift(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                Some(&new),
            )
            .unwrap();
            let existing = BackendLock::for_config(Some(&old)).unwrap();
            let configured = BackendLock::for_config(Some(&new)).unwrap();

            let BackendDriftStatus::Drifted(drift) = status else {
                panic!("expected backend drift")
            };
            assert_eq!(drift.existing(), &existing);
            assert_eq!(drift.configured(), &configured);
        }

        #[test]
        fn inspect_returns_fresh_with_no_backend_and_no_lock() {
            let tmp = tempfile::tempdir().unwrap();

            let status = crate::commands::inspect_backend_drift(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                None::<&BackendConfig>,
            )
            .unwrap();

            assert_eq!(status, BackendDriftStatus::Fresh);
        }

        #[test]
        fn inspect_returns_drifted_when_lock_is_remote_and_config_is_local() {
            let tmp = tempfile::tempdir().unwrap();
            let remote = s3_backend_config("my-bucket", "us-east-1");
            ensure_backend_lock(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                Some(&remote),
            )
            .unwrap();

            let status = crate::commands::inspect_backend_drift(
                &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
                None::<&BackendConfig>,
            )
            .unwrap();
            let existing = BackendLock::for_config(Some(&remote)).unwrap();
            let configured = BackendLock::for_config(None::<&BackendConfig>).unwrap();

            let BackendDriftStatus::Drifted(drift) = status else {
                panic!("expected backend drift")
            };
            assert_eq!(drift.existing(), &existing);
            assert_eq!(drift.configured(), &configured);
        }

        #[test]
        fn drift_warning_names_old_and_new() {
            let old =
                BackendLock::for_config(Some(&local_backend_config("legacy/state.json"))).unwrap();
            let new = BackendLock::for_config(Some(&local_backend_config("state.json"))).unwrap();

            let warning = drift_warning(&old, &new, Path::new("."));

            assert!(warning.contains("legacy/state.json"));
            assert!(warning.contains("state.json"));
            assert!(warning.contains("carina init --migrate-state"));
            assert!(warning.contains("Before running apply, destroy, or state refresh"));
        }

        #[test]
        fn drift_error_names_apply_blocker() {
            let old =
                BackendLock::for_config(Some(&local_backend_config("legacy/state.json"))).unwrap();
            let new = BackendLock::for_config(Some(&local_backend_config("state.json"))).unwrap();

            let error = drift_error_message(DriftCommand::Apply, &old, &new, Path::new("."));

            assert!(error.contains("carina init --migrate-state"));
            assert!(!error.contains("carina init --migrate-state ."));
            assert!(error.contains("Cannot apply without first migrating the state"));
        }

        #[test]
        fn drift_error_names_refresh_blocker() {
            let old =
                BackendLock::for_config(Some(&local_backend_config("legacy/state.json"))).unwrap();
            let new = BackendLock::for_config(Some(&local_backend_config("state.json"))).unwrap();

            let error = drift_error_message(DriftCommand::RefreshState, &old, &new, Path::new("."));

            assert!(error.contains("carina init --migrate-state"));
            assert!(error.contains("Cannot refresh state without first migrating the state"));
            assert!(!error.contains("Cannot apply without first migrating the state"));
        }

        #[test]
        fn drift_error_renders_copy_pasteable_indented_command() {
            let old =
                BackendLock::for_config(Some(&local_backend_config("legacy/state.json"))).unwrap();
            let new = BackendLock::for_config(Some(&local_backend_config("state.json"))).unwrap();

            let error =
                drift_error_message(DriftCommand::Apply, &old, &new, Path::new("infra/foo"));
            let command = error
                .lines()
                .find(|line| line.trim_start().starts_with("carina init --migrate-state"))
                .unwrap();

            assert_eq!(command, "    carina init --migrate-state infra/foo");
        }
    }

    #[test]
    fn ensure_backend_lock_creates_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let config = s3_backend_config("my-bucket", "us-east-1");
        ensure_backend_lock(
            &carina_core::paths::ResolvedPath::new(tmp.path()).unwrap(),
            Some(&config),
        )
        .unwrap();
        assert!(tmp.path().join("carina-backend.lock").exists());
    }

    fn empty_parsed_file() -> carina_core::parser::InferredFile {
        carina_core::parser::InferredFile::default()
    }

    fn validation_with_missing_resource_provenance(
        backend: &str,
        skip_resource_validation: bool,
    ) -> Vec<AppError> {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let base = tempfile::tempdir().unwrap();
        let base = ResolvedPath::new(base.path()).unwrap();
        let mut parsed = crate::test_support::inferred_fixture(&format!(
            "{backend}\nprovider mock {{}}\nmock.test.resource {{ name = 'example' }}\n"
        ));
        // Simulate an input whose resource lost parser provenance.
        parsed.resources[0].declaration = Default::default();
        assert!(carina_core::parser::AnalysisTree::try_from_file(&parsed).is_err());
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &base,
            &mut human_provider_notices(runtime.color_mode()),
        )
        .unwrap();
        let parsed =
            carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed);
        validate_and_resolve_errors(&parsed, &base, &providers, skip_resource_validation, &[])
    }

    #[test]
    fn normal_validation_stops_when_analysis_fails() {
        EXPORT_INFERENCE_RETRIES.set(0);
        let errors = validation_with_missing_resource_provenance(
            "backend local { path = 1 typo = true }",
            false,
        );
        assert!(matches!(
            errors.as_slice(),
            [AppError::AnalysisInvariant(_)]
        ));
        assert_eq!(
            errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["missing declaration provenance for Resource mock.test.resource.<pending>"],
        );
        // Retrying currently returns the same invariant, so also ensure the
        // broken input never reaches export judgement in the first place.
        assert_eq!(EXPORT_INFERENCE_RETRIES.get(), 0);
    }

    #[test]
    fn recovery_validation_keeps_backend_errors_when_analysis_fails() {
        for (backend, expected) in [
            (
                "backend local { path = 1 typo = true }",
                vec![
                    "Invalid attribute 'path' for backend type 'local': Type mismatch: expected String, got Int",
                    "Unknown attribute 'typo' for backend type 'local'",
                ],
            ),
            ("backend gcs {}", vec!["Unsupported backend type: gcs"]),
        ] {
            let errors = validation_with_missing_resource_provenance(backend, true);
            assert_eq!(
                errors
                    .iter()
                    .filter(|error| matches!(error, AppError::AnalysisInvariant(_)))
                    .count(),
                1,
                "one analysis invariant must retain the backend failures: {errors:#?}"
            );
            assert_eq!(
                errors.len(),
                expected.len() + 1,
                "one separate error per backend failure: {errors:#?}"
            );
            let backend_errors: Vec<_> = errors[..expected.len()]
                .iter()
                .map(|error| {
                    assert!(matches!(error, AppError::UnlocatedBackend(_)), "{error:?}");
                    crate::error::format_error_with_source_chain(error)
                })
                .collect();
            assert_eq!(backend_errors, expected, "{backend}");
            assert!(matches!(
                errors.last(),
                Some(AppError::AnalysisInvariant(_))
            ));
        }
    }

    #[test]
    fn backend_validation_keeps_the_typed_error() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let raw = carina_core::parser::parse_file(
            r#"backend s3 {
                bucket = "state"
                key = "state.json"
                region = true
            }"#,
            std::path::Path::new("backend.crn"),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let parsed = carina_core::validation::inference::apply_inference(
            raw,
            &carina_core::schema::SchemaRegistry::new(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        );
        let base = tempfile::tempdir().unwrap();
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();

        let parsed =
            carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed);
        let errors = validate_and_resolve_errors(
            &parsed,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &providers,
            false,
            &[],
        );

        let error = errors
            .iter()
            .find(|error| {
                matches!(
                    error,
                    AppError::BackendAttribute(finding) if matches!(
                        finding.detail(),
                        carina_state::BackendAttributeError::InvalidAttribute { attribute, .. }
                            if attribute == "region"
                    )
                )
            })
            .expect("located, typed backend attribute error");
        let AppError::BackendAttribute(finding) = error else {
            unreachable!("matched the located backend attribute above")
        };
        assert!(matches!(
            finding.detail(),
            carina_state::BackendAttributeError::InvalidAttribute { attribute, .. }
                if attribute == "region"
        ));
        assert_eq!(
            crate::error::format_error_with_source_chain(error),
            error.to_string(),
            "the terminal located finding must render its typed detail once"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_provider_load_error_shows_actual_reason() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let base = tempfile::tempdir().unwrap();
        let source_path = base.path().join("local-provider.wasm");
        let installed_path = base
            .path()
            .join(".carina/providers/file/local-provider/local-provider.wasm");
        std::fs::create_dir_all(installed_path.parent().unwrap()).unwrap();
        std::fs::write(&source_path, b"not a wasm component").unwrap();
        std::fs::write(&installed_path, b"not a wasm component").unwrap();

        let mut parsed = empty_parsed_file();
        parsed.providers.push(ProviderConfig {
            name: "fakeprovider".to_string(),
            source: Some(format!("file://{}", source_path.display()).parse().unwrap()),
            attributes: Default::default(),
            default_tags: Default::default(),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });

        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();
        let parsed =
            carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed);
        let error = validate_and_resolve_with_config(
            &parsed,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &providers,
            false,
            &[],
        )
        .unwrap_err();
        let message = error.to_string();

        assert!(
            message.contains("failed to read provider component"),
            "{message}"
        );
        assert!(!message.contains("Run `carina init`"), "{message}");
    }

    #[test]
    fn missing_provider_source_hint_advertises_registry_and_github_forms() {
        assert_eq!(
            missing_provider_source_message("aws"),
            "Provider 'aws' has no source configured. Add `source = 'carina-rs/<name>'` for a registry provider, or `source = 'github.com/owner/repo'` for a direct GitHub source."
        );
    }

    #[test]
    fn test_provider_without_source_shows_source_hint() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        // A provider without source should tell the user to add source config.
        let mut parsed = empty_parsed_file();
        parsed.providers.push(ProviderConfig {
            name: "awscc".to_string(),
            source: None,
            attributes: Default::default(),
            default_tags: Default::default(),
            version: None,
            revision: None,
            unresolved_attributes: Default::default(),
            binding: None,
        });
        let base_dir = std::path::Path::new("/tmp/nonexistent-carina-test");
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(base_dir).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();
        let parsed =
            carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(parsed);
        let result = validate_and_resolve_with_config(
            &parsed,
            &carina_core::paths::ResolvedPath::new(base_dir).unwrap(),
            &providers,
            false,
            &[],
        );

        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("has no source configured"),
            "Error should tell user to add source. Got: {}",
            msg
        );
    }

    #[test]
    fn upstream_field_check_honors_skip_resource_validation() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        // `destroy` and `state` subcommands pass `skip_resource_validation =
        // true` so they can run on projects whose upstream has drifted.
        // The static upstream-exports check must respect that gate;
        // otherwise a broken upstream would block recovery commands.
        use std::fs;

        let tmp = tempfile::tempdir().unwrap();
        let upstream_dir = tmp.path().join("organizations");
        fs::create_dir(&upstream_dir).unwrap();
        fs::write(
            upstream_dir.join("exports.crn"),
            "exports { accounts: String = \"x\" }\n",
        )
        .unwrap();
        let base = tmp.path().join("downstream");
        fs::create_dir(&base).unwrap();
        fs::write(
            base.join("main.crn"),
            r#"let orgs = upstream_state { source = "../organizations" }
exports {
    bad: String = orgs.missing
}
"#,
        )
        .unwrap();

        let loaded = carina_core::config_loader::load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(&base).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .expect("load");
        let duplicate_declarations = loaded.duplicate_declarations;
        let parsed = loaded.parsed;
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(&base).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();

        // With full validation, the typo is rejected.
        let err = validate_and_resolve_with_config(
            &parsed,
            &carina_core::paths::ResolvedPath::new(&base).unwrap(),
            &providers,
            false,
            &duplicate_declarations,
        )
        .expect_err("full validation must flag the typo");
        assert!(err.to_string().contains("does not export `missing`"));

        // With skip_resource_validation=true, recovery commands pass
        // through despite the typo.
        let result = validate_and_resolve_with_config(
            &parsed,
            &carina_core::paths::ResolvedPath::new(&base).unwrap(),
            &providers,
            true,
            &duplicate_declarations,
        );
        assert!(
            result.is_ok(),
            "skip_resource_validation=true must bypass upstream field check, got: {:?}",
            result.err()
        );
    }

    #[test]
    fn recovery_validation_skips_export_reference_diagnostics() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let base = tempfile::tempdir().unwrap();
        std::fs::write(
            base.path().join("main.crn"),
            "exports { x = typo_binding.attr }\n",
        )
        .unwrap();

        let loaded = carina_core::config_loader::load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .expect("load");
        let parsed = loaded.parsed;
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .expect("providers");

        let recovery_errors = validate_and_resolve_errors(
            &parsed,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &providers,
            true,
            &loaded.duplicate_declarations,
        );
        assert!(
            recovery_errors.iter().all(|error| {
                !matches!(error, AppError::Validation(message) if message.contains("export 'x'"))
            }),
            "recovery validation must skip export reference diagnostics: {recovery_errors:#?}",
        );
    }

    #[test]
    fn module_call_reference_checks_honor_skip_resource_validation() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let fixture = tempfile::tempdir().unwrap();
        let outer = fixture.path().join("outer");
        let inner = fixture.path().join("inner");
        let source = fixture.path().join("source");
        std::fs::create_dir_all(&outer).unwrap();
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            fixture.path().join("main.crn"),
            "let outer = use { source = \"./outer\" }\nouter {}\n",
        )
        .unwrap();
        std::fs::write(
            outer.join("main.crn"),
            r#"let inner = use { source = "../inner" }
let source = use { source = "../source" }
let source_instance = source {}
inner { value = source_instance.value }
attributes { loaded: Bool = true }
"#,
        )
        .unwrap();
        std::fs::write(inner.join("main.crn"), "arguments { value: String }\n").unwrap();
        std::fs::write(source.join("main.crn"), "attributes { value: Int = 1 }\n").unwrap();

        let loaded = carina_core::config_loader::load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .expect("load fixture");
        let providers = ProviderLoad::load(
            &runtime,
            &loaded.parsed.providers,
            &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();

        let full_errors = validate_and_resolve_errors(
            &loaded.parsed,
            &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
            &providers,
            false,
            &loaded.duplicate_declarations,
        );
        assert!(
            full_errors
                .iter()
                .any(|error| matches!(error, AppError::ModuleCall(_))),
            "full validation must use the core module-call finding: {full_errors:#?}",
        );

        let skip_errors = validate_and_resolve_errors(
            &loaded.parsed,
            &carina_core::paths::ResolvedPath::new(fixture.path()).unwrap(),
            &providers,
            true,
            &loaded.duplicate_declarations,
        );
        assert!(
            skip_errors
                .iter()
                .all(|error| !matches!(error, AppError::ModuleCall(_))),
            "recovery validation must gate reference checks and recursive loading: {skip_errors:#?}",
        );
    }

    #[test]
    fn expanded_module_argument_binding_findings_block_recovery_validation() {
        use carina_core::parser::{ArgumentParameter, TypeExpr};

        let parsed = carina_core::parser::parse_file(
            r#"let source = mock.test.Thing { name = "source" }
let child = use { source = "./child" }
child { values = [source] }
"#,
            std::path::Path::new("recovery-binding.crn"),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        )
        .expect("fixture must parse");
        let signatures = HashMap::from([(
            "child".to_string(),
            carina_core::module_resolver::ResolvedModuleSignature {
                arguments: vec![ArgumentParameter {
                    name: "values".to_string(),
                    static_type:
                        carina_core::validation::resolve_consumer_static_type_for_signature(
                            &TypeExpr::List(Box::new(TypeExpr::String)),
                            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
                        ),
                    default: None,
                    description: None,
                    validations: Vec::new(),
                }],
                attributes: IndexMap::new(),
                requires: Vec::new(),
            },
        )]);
        let schemas = carina_core::schema::SchemaRegistry::new();
        let catalog = ProviderContext::new(carina_core::EnvironmentSnapshot::empty());
        let configuration = carina_core::config_loader::load_buffer_configuration(
            &parsed,
            &schemas,
            &catalog,
            carina_core::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        let report = carina_core::validation::check_bare_binding_uses(
            &carina_core::validation::ValidationTypeContext::new_providerless(
                configuration.judged(),
                &catalog,
                &signatures,
            ),
        );
        assert!(!report.is_ready(), "fixture must produce a binding finding");

        let mut errors = Vec::new();
        extend_expanded_binding_use_errors(
            &mut errors,
            &report,
            &[] as &[carina_core::resource::LiveComposition<
                carina_core::resource::ParserPlaceholder,
            >],
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
        );
        assert!(
            errors.iter().any(|error| {
                matches!(error, AppError::ModuleCall(finding)
                    if finding.kind()
                        == carina_core::validation::ModuleCallFindingKind::BindingUse)
            }),
            "the post-expansion core pass must retain module-argument binding findings: {errors:#?}",
        );
    }

    #[test]
    fn duplicate_declaration_check_honors_skip_resource_validation() {
        let runtime = crate::test_support::TestCommandRuntime::new();
        let base = tempfile::tempdir().unwrap();
        std::fs::write(
            base.path().join("a.crn"),
            "exports {\n  x = \"from-a\"\n}\n",
        )
        .unwrap();
        std::fs::write(
            base.path().join("b.crn"),
            "exports {\n  x = \"from-b\"\n}\n",
        )
        .unwrap();

        let loaded = carina_core::config_loader::load_configuration_with_config(
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &ProviderContext::new(carina_core::EnvironmentSnapshot::empty()),
            &carina_core::schema::SchemaRegistry::new(),
        )
        .expect("load");
        let duplicate_declarations = loaded.duplicate_declarations;
        let parsed = loaded.parsed;
        let providers = ProviderLoad::load(
            &runtime,
            &parsed.providers,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &mut crate::commands::human_provider_notices(runtime.color_mode()),
        )
        .unwrap();

        let err = validate_and_resolve_with_config(
            &parsed,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &providers,
            false,
            &duplicate_declarations,
        )
        .expect_err("full validation must reject duplicate declarations");
        assert!(err.to_string().contains("duplicate export 'x'"));

        let result = validate_and_resolve_with_config(
            &parsed,
            &carina_core::paths::ResolvedPath::new(base.path()).unwrap(),
            &providers,
            true,
            &duplicate_declarations,
        );
        assert!(
            result.is_ok(),
            "skip_resource_validation=true must bypass duplicate declarations, got: {:?}",
            result.err()
        );
    }

    struct ResourceCreateOnlyEnumFactory {
        enum_provider: &'static str,
    }

    impl carina_core::provider::ProviderFactory for ResourceCreateOnlyEnumFactory {
        fn name(&self) -> &str {
            "awscc"
        }

        fn display_name(&self) -> &str {
            "AWSCC resource create-only enum test provider"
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
        ) -> carina_core::provider::BoxFuture<
            '_,
            carina_core::provider::ProviderResult<carina_core::provider::UnboundProvider>,
        > {
            Box::pin(async {
                Ok(carina_core::provider::UnboundProvider::new(Box::new(
                    carina_provider_mock::ConfiguredBuiltinMock::new(
                        carina_provider_mock::MockBehavior::default(),
                        carina_provider_mock::MockScope::memory(),
                    )
                    .create_provider()
                    .into_inner_for_test(),
                )
                    as Box<dyn carina_core::provider::Provider>))
            })
        }

        fn create_normalizer(
            &self,
            _config: &carina_core::provider::ProviderSession,
        ) -> carina_core::provider::BoxFuture<
            '_,
            carina_core::provider::ProviderResult<
                Box<dyn carina_core::provider::ProviderNormalizer>,
            >,
        > {
            Box::pin(async {
                Ok(Box::new(carina_core::provider::NoopNormalizer)
                    as Box<dyn carina_core::provider::ProviderNormalizer>)
            })
        }

        fn schema_witness(&self) -> carina_core::schema::ValidatedProviderSchemaWitness {
            carina_core::schema::ValidatedProviderSchemaWitness::new(
                self.schemas(),
                Default::default(),
                Vec::new(),
            )
            .unwrap()
        }

        fn schemas(&self) -> Vec<carina_core::schema::ValidatedResourceSchema> {
            let schema_drafts: Vec<carina_core::schema::ResourceSchema> = {
                vec![
                    carina_core::schema::ResourceSchema::new("ec2.Subnet").attribute(
                        carina_core::schema::AttributeSchema::optional(
                            "placement_region",
                            carina_core::schema::AttributeType::enum_(
                                carina_core::schema::TypeIdentity::new(
                                    Some(self.enum_provider),
                                    Vec::<String>::new(),
                                    "Region",
                                ),
                                None,
                                Vec::new(),
                                None,
                                Some(carina_core::schema::DslTransform::HyphenToUnderscore),
                            ),
                        )
                        .create_only()
                        .build(),
                    ),
                ]
            };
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

    fn resource_create_only_enum_file(raw_region: &str) -> carina_core::parser::InferredFile {
        crate::test_support::inferred_fixture(&format!(
            "awscc.ec2.Subnet {{ placement_region = {raw_region} }}\n"
        ))
    }

    #[test]
    fn validate_and_resolve_canonicalizes_resource_create_only_enums_before_anonymous_hash() {
        let base_dir = tempfile::tempdir().unwrap();
        let awscc = resource_create_only_enum_file("awscc.Region.ap_northeast_1");
        let aws = resource_create_only_enum_file("aws.Region.ap_northeast_1");

        let providers = ProviderLoad::for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            crate::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                ResourceCreateOnlyEnumFactory {
                    enum_provider: "awscc",
                },
            )]),
            &awscc.providers,
        );
        let awscc = carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(awscc);
        let awscc = validate_and_resolve_with_config(
            &awscc,
            &carina_core::paths::ResolvedPath::new(base_dir.path()).unwrap(),
            &providers,
            false,
            &[],
        )
        .expect("awscc spelling must validate");

        let providers = ProviderLoad::for_test_with_provider_phase(
            &crate::test_support::TestCommandRuntime::new(),
            crate::wiring::LoadedProviderFactory::for_test(vec![Box::new(
                ResourceCreateOnlyEnumFactory {
                    enum_provider: "aws",
                },
            )]),
            &aws.providers,
        );
        let aws = carina_core::config_loader::InferredRootDirectory::from_parsed_for_test(aws);
        let aws = validate_and_resolve_with_config(
            &aws,
            &carina_core::paths::ResolvedPath::new(base_dir.path()).unwrap(),
            &providers,
            false,
            &[],
        )
        .expect("aws spelling must validate");

        assert_eq!(
            awscc.resources[0]
                .id
                .identity_str()
                .expect("resolved identity"),
            aws.resources[0]
                .id
                .identity_str()
                .expect("resolved identity"),
            "resource create-only enum spelling must canonicalize before anonymous hash"
        );
    }
}
