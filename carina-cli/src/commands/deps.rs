use std::collections::HashSet;
use std::path::PathBuf;

use carina_core::EnvironmentSnapshot;
use carina_core::parser::ProviderContext;
use carina_core::paths::ResolvedPath;
use carina_core::upstream_exports::UpstreamBootstrapContext;
use carina_core::upstream_graph::walk_upstream_graph;
use serde::Serialize;

use crate::error::AppError;

#[derive(Serialize)]
struct Directory {
    directory: String,
    upstreams: Vec<Upstream>,
}

#[derive(Serialize)]
struct Upstream {
    binding: String,
    source: String,
}

pub fn run_deps(paths: &[PathBuf], environment: EnvironmentSnapshot) -> Result<String, AppError> {
    let base = super::shared::upstream_graph::canonical_cwd()?;
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut errors = Vec::new();
    for path in paths {
        match ResolvedPath::new(path).and_then(|directory| {
            directory.metadata()?;
            Ok(directory)
        }) {
            Ok(directory) => {
                if !seen.insert(directory.identity()) {
                    errors.push(AppError::Config(format!(
                        "directory '{}' given more than once",
                        directory.identity().render_relative_to(&base)
                    )));
                }
                roots.push(directory);
            }
            Err(error) => errors.push(AppError::ValidationFileRead {
                file: path.clone(),
                error,
            }),
        }
    }
    // Intentionally no runtime, provider catalog, lock file, or user directories.
    let bootstrap = UpstreamBootstrapContext::from_runtime(&ProviderContext::new(environment));
    let graph = match walk_upstream_graph(&roots, &bootstrap, &base) {
        Ok(graph) => graph,
        Err(findings) => {
            errors.extend(
                findings
                    .into_iter()
                    .map(|error| super::shared::upstream_graph::into_app_error(error, &base)),
            );
            return Err(super::shared::upstream_graph::collect_errors(errors));
        }
    };
    if !errors.is_empty() {
        return Err(super::shared::upstream_graph::collect_errors(errors));
    }
    let mut output = String::new();
    for root in roots {
        let row = Directory {
            directory: root.identity().render_relative_to(&base),
            upstreams: graph
                .upstreams(&root.identity())
                .expect("every root belongs to the completed graph")
                .iter()
                .map(|edge| Upstream {
                    binding: edge.binding().to_owned(),
                    source: edge.source().identity().render_relative_to(&base),
                })
                .collect(),
        };
        output.push_str(&serde_json::to_string(&row).expect("dependency strings serialize"));
        output.push('\n');
    }
    Ok(output)
}
