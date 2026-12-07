//! Metadata-only upstream traversal. Only a successful walk can publish edges.

use std::collections::{HashMap, HashSet};

use crate::paths::{CanonicalPath, ResolvedPath};
use crate::upstream_exports::{
    MissingUpstreamDirectory, UpstreamBootstrapContext, UpstreamDirectoryError,
    UpstreamDirectoryResolutionError, UpstreamSourceIdentity,
};

/// An acyclic graph of canonical directory identities. Its fields and
/// construction are private so a failed or incomplete walk cannot expose edges.
#[derive(Debug)]
pub struct UpstreamGraph {
    edges: HashMap<CanonicalPath, CheckedUpstreamSources>,
}

impl UpstreamGraph {
    /// Direct upstreams, sorted by binding. Repeated sources retain each binding.
    pub fn upstreams(&self, directory: &CanonicalPath) -> Option<&CheckedUpstreamSources> {
        self.edges.get(directory)
    }
}

/// Pinned direct sources whose entire transitive graph has passed the walk.
/// Backend consumers require this proof rather than resolving raw declarations again.
#[derive(Debug)]
pub struct CheckedUpstreamSources(Vec<UpstreamSourceIdentity>);

impl std::ops::Deref for CheckedUpstreamSources {
    type Target = [UpstreamSourceIdentity];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug)]
pub enum UpstreamGraphError {
    /// Only the cycle, with the first identity repeated at the end.
    Cycle(Vec<CanonicalPath>),
    MissingSource(MissingUpstreamDirectory),
    SourceResolution(UpstreamDirectoryResolutionError),
    Load {
        directory: CanonicalPath,
        binding: Option<String>,
        message: String,
    },
}

impl UpstreamGraphError {
    pub fn render(&self, base: &CanonicalPath) -> String {
        match self {
            Self::Cycle(nodes) => format!(
                "upstream_state cycle: {}",
                nodes
                    .iter()
                    .map(|node| node.render_relative_to(base))
                    .collect::<Vec<_>>()
                    .join(" → ")
            ),
            Self::MissingSource(error) => error.render(base),
            Self::SourceResolution(error) => error.to_string(),
            Self::Load {
                binding: Some(binding),
                message,
                ..
            } => format!("upstream_state '{binding}': {message}"),
            Self::Load { message, .. } => message.clone(),
        }
    }
}

/// Walk every root and transitive upstream through the bootstrap metadata
/// loader. `base` controls diagnostic labels only; it is the caller's canonical
/// cwd. Providers, current values, and backends are never loaded.
pub fn walk_upstream_graph(
    roots: &[ResolvedPath],
    bootstrap: &UpstreamBootstrapContext,
    base: &CanonicalPath,
) -> Result<UpstreamGraph, Vec<UpstreamGraphError>> {
    let mut walk = Walk::new(bootstrap, base);
    for root in roots {
        walk.visit(root, None);
    }
    if walk.errors.is_empty() {
        Ok(UpstreamGraph { edges: walk.edges })
    } else {
        Err(walk.errors)
    }
}

/// Check declarations from the caller's already-parsed or saved snapshot.
/// The root declarations belong to the caller's parsed or saved snapshot; every
/// upstream directory still enters exclusively through `load_metadata`.
pub fn walk_upstream_sources<B: crate::resource::BindingAddress>(
    directory: &ResolvedPath,
    declarations: &[crate::parser::UpstreamState<B>],
    bootstrap: &UpstreamBootstrapContext,
    base: &CanonicalPath,
) -> Result<CheckedUpstreamSources, Vec<UpstreamGraphError>> {
    let mut walk = Walk::new(bootstrap, base);
    walk.stack.push(directory.identity());
    let sources = walk.visit_sources(&directory.with_diagnostic_base(base), declarations);
    walk.stack.pop();
    if walk.errors.is_empty() {
        Ok(sources)
    } else {
        Err(walk.errors)
    }
}

struct Walk<'a> {
    bootstrap: &'a UpstreamBootstrapContext,
    base: &'a CanonicalPath,
    edges: HashMap<CanonicalPath, CheckedUpstreamSources>,
    finished: HashSet<CanonicalPath>,
    reported_cycles: HashSet<Vec<CanonicalPath>>,
    stack: Vec<CanonicalPath>,
    errors: Vec<UpstreamGraphError>,
}

impl<'a> Walk<'a> {
    fn new(bootstrap: &'a UpstreamBootstrapContext, base: &'a CanonicalPath) -> Self {
        Self {
            bootstrap,
            base,
            edges: HashMap::new(),
            finished: HashSet::new(),
            reported_cycles: HashSet::new(),
            stack: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn visit(&mut self, directory: &ResolvedPath, binding: Option<&str>) {
        let identity = directory.identity();
        if let Some(start) = self.stack.iter().position(|node| node == &identity) {
            let mut cycle = self.stack[start..].to_vec();
            cycle.push(identity);
            if self.reported_cycles.insert(cycle.clone()) {
                self.errors.push(UpstreamGraphError::Cycle(cycle));
            }
            return;
        }
        if self.finished.contains(&identity) {
            return;
        }
        let directory = directory.with_diagnostic_base(self.base);
        let loaded = match self.bootstrap.load_metadata(&directory) {
            Ok(loaded) => loaded,
            Err(message) => {
                self.errors.push(UpstreamGraphError::Load {
                    directory: identity.clone(),
                    binding: binding.map(str::to_owned),
                    message,
                });
                self.finished.insert(identity);
                return;
            }
        };
        self.stack.push(identity.clone());
        let edges = self.visit_sources(&directory, &loaded.parsed.upstream_states);
        self.stack.pop();
        self.finished.insert(identity.clone());
        self.edges.insert(identity, edges);
    }

    fn visit_sources<B: crate::resource::BindingAddress>(
        &mut self,
        directory: &ResolvedPath,
        declarations: &[crate::parser::UpstreamState<B>],
    ) -> CheckedUpstreamSources {
        let mut declarations = declarations.iter().collect::<Vec<_>>();
        declarations.sort_by_key(|declaration| declaration.binding.to_string());
        let mut edges = Vec::new();
        for declaration in declarations {
            match UpstreamSourceIdentity::resolve_directory(declaration, directory) {
                Ok(edge) => {
                    self.visit(edge.source(), Some(edge.binding()));
                    edges.push(edge);
                }
                Err(UpstreamDirectoryError::Missing(error)) => {
                    self.errors.push(UpstreamGraphError::MissingSource(error))
                }
                Err(UpstreamDirectoryError::Resolution(error)) => self
                    .errors
                    .push(UpstreamGraphError::SourceResolution(error)),
            }
        }
        CheckedUpstreamSources(edges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn directory(root: &Path, name: &str, declarations: &str) -> ResolvedPath {
        let path = root.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(
            path.join("backend.crn"),
            "backend local { path = env('UNUSED_GRAPH_BACKEND') }\n",
        )
        .unwrap();
        fs::write(
            path.join("main.crn"),
            "mock.test.resource { name = 'test' }\nexports { n: String = 'x' }\n",
        )
        .unwrap();
        fs::write(path.join("upstreams.crn"), declarations).unwrap();
        ResolvedPath::new(path).unwrap()
    }

    fn bootstrap() -> UpstreamBootstrapContext {
        UpstreamBootstrapContext::from_runtime(&crate::parser::ProviderContext::new(
            crate::EnvironmentSnapshot::empty(),
        ))
    }

    #[test]
    fn upstream_graph_diamond_is_acyclic_and_edges_are_sorted() {
        let root = tempfile::tempdir().unwrap();
        let a = directory(root.path(), "a", "");
        directory(
            root.path(),
            "b",
            "let a = upstream_state { source = '../a' }\n",
        );
        directory(
            root.path(),
            "c",
            "let a = upstream_state { source = '../a' }\n",
        );
        let d = directory(
            root.path(),
            "d",
            "let c = upstream_state { source = '../c' }\nlet b = upstream_state { source = '../b' }\n",
        );
        let base = CanonicalPath::new(root.path()).unwrap();
        let graph = walk_upstream_graph(&[d.clone(), a.clone()], &bootstrap(), &base).unwrap();
        let edges = graph.upstreams(&d.identity()).unwrap();
        assert_eq!(
            edges.iter().map(|edge| edge.binding()).collect::<Vec<_>>(),
            ["b", "c"]
        );
        assert!(graph.upstreams(&a.identity()).unwrap().is_empty());
        assert_eq!(
            graph.upstreams(&edges[0].source().identity()).unwrap()[0]
                .source()
                .identity(),
            a.identity()
        );
    }

    #[test]
    fn upstream_graph_reports_only_the_cycle_nodes() {
        let root = tempfile::tempdir().unwrap();
        let lead = directory(
            root.path(),
            "lead",
            "let x = upstream_state { source = '../x' }\n",
        );
        directory(
            root.path(),
            "x",
            "let y = upstream_state { source = '../y' }\n",
        );
        directory(
            root.path(),
            "y",
            "let x = upstream_state { source = '../x' }\n",
        );
        let base = CanonicalPath::new(root.path()).unwrap();
        let errors = walk_upstream_graph(&[lead], &bootstrap(), &base).unwrap_err();
        assert_eq!(errors.len(), 1);
        let UpstreamGraphError::Cycle(nodes) = &errors[0] else {
            panic!("expected a cycle: {errors:?}");
        };
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes.first(), nodes.last());
        assert_eq!(errors[0].render(&base), "upstream_state cycle: x → y → x");
    }

    #[test]
    fn upstream_graph_collects_missing_sources_and_load_failures() {
        let root = tempfile::tempdir().unwrap();
        let down = directory(
            root.path(),
            "down",
            "let missing = upstream_state { source = '../missing' }\nlet empty = upstream_state { source = '../empty' }\n",
        );
        fs::create_dir(root.path().join("empty")).unwrap();
        let base = CanonicalPath::new(root.path()).unwrap();
        let errors = walk_upstream_graph(&[down], &bootstrap(), &base).unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .any(|e| e.render(&base) == "upstream_state 'empty': No .crn files found in empty")
        );
        assert!(errors.iter().any(|e| e.render(&base)
            == "upstream_state 'missing' in down: source '../missing' does not exist"));
    }

    #[test]
    fn upstream_graph_reports_duplicate_self_cycles_once() {
        let root = tempfile::tempdir().unwrap();
        let node = directory(
            root.path(),
            "x",
            "let a = upstream_state { source = '.' }\nlet b = upstream_state { source = '.' }\n",
        );
        let base = CanonicalPath::new(root.path()).unwrap();
        let errors = walk_upstream_graph(&[node.clone(), node], &bootstrap(), &base).unwrap_err();
        let rendered = errors
            .iter()
            .map(|error| error.render(&base))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            rendered.matches("upstream_state cycle: x → x").count(),
            1,
            "{rendered}"
        );
    }

    #[test]
    fn upstream_graph_root_load_failure_keeps_bare_loader_message() {
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("empty");
        fs::create_dir(&empty).unwrap();
        let base = CanonicalPath::new(root.path()).unwrap();
        let errors = walk_upstream_graph(&[ResolvedPath::new(empty).unwrap()], &bootstrap(), &base)
            .unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].render(&base), "No .crn files found in empty");
    }

    #[test]
    fn upstream_graph_transitive_parse_failure_keeps_the_binding() {
        let root = tempfile::tempdir().unwrap();
        let down = directory(
            root.path(),
            "down",
            "let broken = upstream_state { source = '../broken' }\n",
        );
        let broken = directory(root.path(), "broken", "");
        fs::write(root.path().join("broken/main.crn"), "let =").unwrap();
        let base = CanonicalPath::new(root.path()).unwrap();
        let bootstrap = bootstrap();
        let message = bootstrap
            .load_metadata(&broken.with_diagnostic_base(&base))
            .err()
            .unwrap();
        let errors = walk_upstream_graph(&[down], &bootstrap, &base).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].render(&base),
            format!("upstream_state 'broken': {message}")
        );
    }

    #[test]
    fn upstream_graph_selected_sources_include_the_declaring_directory_in_cycles() {
        let root = tempfile::tempdir().unwrap();
        let directory = directory(root.path(), "node", "");
        let declarations = [crate::parser::UpstreamState {
            binding: crate::resource::RelativeBindingName::new("me"),
            source: ".".into(),
        }];
        let base = CanonicalPath::new(root.path()).unwrap();
        let errors = walk_upstream_sources(&directory, &declarations, &bootstrap(), &base)
            .expect_err("selected or saved declarations must include their root in cycle checking");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].render(&base), "upstream_state cycle: node → node");
    }
}
