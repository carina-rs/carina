use carina_core::parser::ProviderContext;
use carina_core::paths::{CanonicalPath, ResolvedPath};
use carina_core::upstream_exports::UpstreamBootstrapContext;
use carina_core::upstream_graph::{
    CheckedUpstreamSources, UpstreamGraphError, walk_upstream_sources,
};

use crate::error::AppError;

pub(crate) fn canonical_cwd() -> Result<CanonicalPath, AppError> {
    CanonicalPath::new(".").map_err(|error| {
        AppError::CommandInput(std::sync::Arc::new(
            crate::error::CommandInputError::StartupDirectory { error },
        ))
    })
}

pub(crate) fn check_sources<B: carina_core::resource::BindingAddress>(
    declarations: &[carina_core::parser::UpstreamState<B>],
    directory: &ResolvedPath,
    context: &ProviderContext,
) -> Result<CheckedUpstreamSources, AppError> {
    let base = canonical_cwd()?;
    walk_upstream_sources(
        directory,
        declarations,
        &UpstreamBootstrapContext::from_runtime(context),
        &base,
    )
    .map_err(|errors| graph_error(errors, &base))
}

fn graph_error(errors: Vec<UpstreamGraphError>, base: &CanonicalPath) -> AppError {
    collect_errors(
        errors
            .into_iter()
            .map(|error| into_app_error(error, base))
            .collect(),
    )
}

pub(crate) fn into_app_error(error: UpstreamGraphError, base: &CanonicalPath) -> AppError {
    match error {
        UpstreamGraphError::SourceResolution(error) => {
            AppError::UpstreamDirectoryResolution(Box::new(error))
        }
        error => AppError::Config(error.render(base)),
    }
}

pub(crate) fn collect_errors(mut errors: Vec<AppError>) -> AppError {
    if errors.len() == 1 {
        errors.remove(0)
    } else {
        AppError::UpstreamGraphErrors(errors)
    }
}
