use carina_core::parser::ProviderContext;
use carina_core::paths::{CanonicalPath, ResolvedPath};
use carina_core::upstream_exports::UpstreamBootstrapContext;
use carina_core::upstream_graph::{
    CheckedUpstreamSources, UpstreamGraphError, walk_upstream_sources,
};

use crate::error::AppError;

pub(crate) fn canonical_cwd() -> Option<CanonicalPath> {
    canonical_cwd_from(CanonicalPath::new("."))
}

pub(crate) fn canonical_cwd_from(cwd: std::io::Result<CanonicalPath>) -> Option<CanonicalPath> {
    cwd.ok()
}

pub(crate) fn check_sources<B: carina_core::resource::BindingAddress>(
    declarations: &[carina_core::parser::UpstreamState<B>],
    directory: &ResolvedPath,
    context: &ProviderContext,
) -> Result<CheckedUpstreamSources, AppError> {
    let base = canonical_cwd();
    walk_upstream_sources(
        directory,
        declarations,
        &UpstreamBootstrapContext::from_runtime(context),
        base.as_ref(),
    )
    .map_err(|errors| graph_error(errors, base.as_ref()))
}

fn graph_error(errors: Vec<UpstreamGraphError>, base: Option<&CanonicalPath>) -> AppError {
    collect_errors(
        errors
            .into_iter()
            .map(|error| into_app_error(error, base))
            .collect(),
    )
}

pub(crate) fn into_app_error(error: UpstreamGraphError, base: Option<&CanonicalPath>) -> AppError {
    match error {
        UpstreamGraphError::SourceResolution(error) => {
            AppError::UpstreamDirectoryResolution(Box::new(error))
        }
        UpstreamGraphError::Load {
            declaration, error, ..
        } => AppError::UpstreamGraphLoad(Box::new(crate::error::UpstreamGraphLoadFailure {
            location: None,
            declaration,
            error,
        })),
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
