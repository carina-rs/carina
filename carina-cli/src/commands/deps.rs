use std::collections::HashSet;
use std::path::PathBuf;

use carina_core::EnvironmentSnapshot;
use carina_core::parser::ProviderContext;
use carina_core::paths::{CanonicalPath, ResolvedPath};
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
    let base = CanonicalPath::new(".").ok();
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut errors = Vec::new();
    for path in paths {
        match ResolvedPath::new(path) {
            Ok(directory) => {
                if seen.insert(directory.identity()) {
                    roots.push(directory);
                } else {
                    errors.push(format!(
                        "directory '{}' given more than once",
                        directory.identity().render_relative_to(base.as_ref()),
                    ));
                }
            }
            Err(error) => errors.push(
                AppError::ValidationFileRead {
                    file: path.clone(),
                    error,
                }
                .to_string(),
            ),
        }
    }
    // No runtime, installed provider catalog, user directories, or backend.
    let bootstrap = UpstreamBootstrapContext::from_runtime(&ProviderContext::new(environment));
    let graph = match walk_upstream_graph(&roots, &bootstrap, base.as_ref()) {
        Ok(graph) => graph,
        Err(findings) => {
            errors.extend(findings.iter().map(|error| error.render(base.as_ref())));
            return Err(AppError::Config(errors.join("\n")));
        }
    };
    if !errors.is_empty() {
        return Err(AppError::Config(errors.join("\n")));
    }

    let mut output = String::new();
    for root in roots {
        let row = Directory {
            directory: root.identity().render_relative_to(base.as_ref()),
            upstreams: graph
                .upstreams(&root.identity())
                .expect("every root belongs to the completed graph")
                .iter()
                .map(|edge| Upstream {
                    binding: edge.binding().to_owned(),
                    source: edge.source().identity().render_relative_to(base.as_ref()),
                })
                .collect(),
        };
        output.push_str(&serde_json::to_string(&row).expect("dependency strings serialize"));
        output.push('\n');
    }
    Ok(output)
}
