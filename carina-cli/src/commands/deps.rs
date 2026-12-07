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
    run_deps_with_base(
        paths,
        environment,
        super::shared::upstream_graph::canonical_cwd(),
    )
}

fn run_deps_with_base(
    paths: &[PathBuf],
    environment: EnvironmentSnapshot,
    base: Option<carina_core::paths::CanonicalPath>,
) -> Result<String, AppError> {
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
                        directory.identity().render_relative_to(base.as_ref())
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
    let graph =
        match walk_upstream_graph(&roots, &bootstrap, base.as_ref()) {
            Ok(graph) => graph,
            Err(findings) => {
                errors.extend(findings.into_iter().map(|error| {
                    super::shared::upstream_graph::into_app_error(error, base.as_ref())
                }));
                return Err(super::shared::upstream_graph::collect_errors(errors));
            }
        };
    if !errors.is_empty() {
        return Err(super::shared::upstream_graph::collect_errors(errors));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deps_upstream_graph_falls_back_to_absolute_labels_without_cwd() {
        let root = tempfile::tempdir().unwrap();
        for name in ["upstream", "downstream"] {
            let directory = root.path().join(name);
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(
                directory.join("main.crn"),
                "exports { value: String = 'fixture' }\n",
            )
            .unwrap();
        }
        std::fs::write(
            root.path().join("downstream/upstreams.crn"),
            "let prior = upstream_state { source = '../upstream' }\n",
        )
        .unwrap();
        let base = super::super::shared::upstream_graph::canonical_cwd_from(Err(
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "cwd unavailable"),
        ));
        let output = run_deps_with_base(
            &[root.path().join("downstream")],
            EnvironmentSnapshot::empty(),
            base,
        )
        .expect("cwd is only a diagnostic base, so absolute project paths must still work");
        let row: serde_json::Value = serde_json::from_str(&output).unwrap();
        for (label, directory) in [
            (&row["directory"], "downstream"),
            (&row["upstreams"][0]["source"], "upstream"),
        ] {
            let expected = serde_json::to_value(
                ResolvedPath::new(root.path().join(directory))
                    .unwrap()
                    .identity(),
            )
            .unwrap();
            assert_eq!(
                label.as_str().unwrap(),
                expected
                    .as_str()
                    .unwrap()
                    .replace(std::path::MAIN_SEPARATOR, "/")
            );
            assert!(std::path::Path::new(label.as_str().unwrap()).is_absolute());
        }
    }
}
