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
    into_app_error_at(error, None, base)
}

pub(crate) fn into_app_error_at(
    error: UpstreamGraphError,
    location: Option<carina_core::parser::DeclarationLocation>,
    base: Option<&CanonicalPath>,
) -> AppError {
    match error {
        UpstreamGraphError::SourceResolution(error) => match location {
            Some(location) => AppError::UpstreamDirectoryResolutionAtDeclaration(Box::new(
                carina_core::parser::Located::new(location, error),
            )),
            None => AppError::UpstreamDirectoryResolution(Box::new(error)),
        },
        UpstreamGraphError::Load {
            declaration, error, ..
        } => AppError::UpstreamGraphLoad(Box::new(crate::error::UpstreamGraphLoadFailure {
            location,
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

/// Attach authored locations once, matching both binding and source so even
/// duplicate declarations retain their own source spans. Presentation remains
/// specific to the command or structured validation report.
/// The caller supplies analysis so its invariant failures survive even when
/// the walk has no upstream findings.
pub(crate) fn at_declarations(
    analysis: Result<
        carina_core::config_loader::InferredRootAnalysis<'_>,
        carina_core::parser::AnalysisTreeError,
    >,
    project: &ResolvedPath,
    findings: Vec<UpstreamGraphError>,
    mut present: impl FnMut(
        UpstreamGraphError,
        Option<carina_core::parser::DeclarationLocation>,
    ) -> AppError,
) -> Vec<AppError> {
    let mut errors = Vec::new();
    let mut declarations = match analysis {
        Ok(analysis) => analysis.tree().upstream_states().to_vec(),
        Err(error) => {
            errors.push(AppError::AnalysisInvariant(error));
            Vec::new()
        }
    };
    let project_identity = project.identity();
    for finding in findings {
        use carina_core::upstream_graph::UpstreamGraphError;
        let declaration_key = match &finding {
            UpstreamGraphError::MissingSource(error) => Some((
                error.directory(),
                error.binding(),
                std::borrow::Cow::Borrowed(error.source_path()),
            )),
            UpstreamGraphError::SourceResolution(error) => Some((
                error.directory(),
                error.binding(),
                std::borrow::Cow::Borrowed(error.source_path()),
            )),
            UpstreamGraphError::Load {
                declaration: Some(declaration),
                ..
            } => Some((
                declaration.directory(),
                declaration.binding(),
                declaration.source().to_string_lossy(),
            )),
            UpstreamGraphError::Cycle(_)
            | UpstreamGraphError::Load {
                declaration: None, ..
            } => None,
        };
        // Consume each authored declaration once, matching both binding and
        // source so duplicate bindings keep their own file and span.
        let location = declaration_key
            .filter(|(directory, _, _)| *directory == &project_identity)
            .and_then(|(_, binding, source)| {
                declarations
                    .iter()
                    .position(|declaration| {
                        declaration.detail().binding.as_str() == binding
                            && declaration.detail().source.to_string_lossy() == source
                    })
                    .map(|index| declarations.remove(index).location().clone())
            });
        errors.push(present(finding, location));
    }
    errors
}
