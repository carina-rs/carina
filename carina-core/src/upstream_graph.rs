//! Metadata-only upstream traversal. Only a successful walk can publish edges.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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
pub struct CheckedUpstreamSources(Vec<CheckedUpstreamSource>);

/// One edge published only after its complete upstream graph passes checking.
#[derive(Debug)]
pub struct CheckedUpstreamSource(UpstreamSourceIdentity);

impl CheckedUpstreamSource {
    pub fn binding(&self) -> &str {
        self.0.binding()
    }

    pub fn source(&self) -> &ResolvedPath {
        self.0.source()
    }

    pub fn identity(&self) -> &UpstreamSourceIdentity {
        &self.0
    }
}

impl std::ops::Deref for CheckedUpstreamSources {
    type Target = [CheckedUpstreamSource];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl CheckedUpstreamSources {
    fn new(edges: Vec<UpstreamSourceIdentity>) -> Self {
        Self(edges.into_iter().map(CheckedUpstreamSource).collect())
    }
}

/// Direct sources whose directory metadata loaded successfully. Unlike
/// `CheckedUpstreamSources`, this grants only static export discovery, never
/// backend access: another branch or a transitive source may have failed.
#[derive(Debug)]
pub struct AcceptedUpstreamSources(Vec<UpstreamSourceIdentity>);

impl AcceptedUpstreamSources {
    pub(crate) fn source_for<B: crate::resource::BindingAddress>(
        &self,
        declaration: &crate::parser::UpstreamState<B>,
    ) -> Option<&ResolvedPath> {
        self.0
            .iter()
            .find(|edge| edge.matches_declaration(declaration))
            .map(UpstreamSourceIdentity::source)
    }
}

/// A failed walk retains only discovery authority for accepted directories.
/// Checked backend edges can be obtained only when every finding is absent.
#[derive(Debug)]
pub struct UpstreamSourcesReport {
    sources: AcceptedUpstreamSources,
    errors: Vec<UpstreamSourceFinding>,
}

/// The direct declaration that led the shared walk to a failure. Consumers
/// can retain construction-time provider context even for a transitive error.
#[derive(Debug)]
pub struct UpstreamSourceFinding {
    binding: String,
    error: UpstreamGraphError,
}

impl UpstreamSourceFinding {
    pub fn into_parts(self) -> (String, UpstreamGraphError) {
        (self.binding, self.error)
    }
}

impl UpstreamSourcesReport {
    pub fn into_parts(self) -> (AcceptedUpstreamSources, Vec<UpstreamGraphError>) {
        (
            self.sources,
            self.errors
                .into_iter()
                .map(|finding| finding.error)
                .collect(),
        )
    }

    pub fn into_checked(self) -> Result<CheckedUpstreamSources, Vec<UpstreamSourceFinding>> {
        if self.errors.is_empty() {
            Ok(CheckedUpstreamSources::new(self.sources.0))
        } else {
            Err(self.errors)
        }
    }
}

#[derive(Debug)]
pub enum UpstreamGraphError {
    /// Only the cycle, with the first identity repeated at the end.
    Cycle(Vec<CanonicalPath>),
    MissingSource(MissingUpstreamDirectory),
    SourceResolution(UpstreamDirectoryResolutionError),
    Load {
        declaration: Option<UpstreamLoadDeclaration>,
        error: Arc<crate::config_loader::ConfigurationLoadFailure>,
    },
}

#[derive(Debug)]
pub struct UpstreamLoadDeclaration {
    directory: CanonicalPath,
    binding: String,
    source: std::path::PathBuf,
}

impl UpstreamLoadDeclaration {
    pub fn directory(&self) -> &CanonicalPath {
        &self.directory
    }
    pub fn binding(&self) -> &str {
        &self.binding
    }
    pub fn source(&self) -> &std::path::Path {
        &self.source
    }
}

impl UpstreamGraphError {
    pub fn render(&self, base: Option<&CanonicalPath>) -> String {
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
                declaration: Some(declaration),
                error,
                ..
            } => format!("upstream_state '{}': {error}", declaration.binding()),
            Self::Load { error, .. } => error.to_string(),
        }
    }
}

/// Walk every root and transitive upstream through the bootstrap metadata
/// loader. `base` controls diagnostic labels only; it is the caller's canonical
/// cwd. Providers, current values, and backends are never loaded.
pub fn walk_upstream_graph(
    roots: &[ResolvedPath],
    bootstrap: &UpstreamBootstrapContext,
    base: Option<&CanonicalPath>,
) -> Result<UpstreamGraph, Vec<UpstreamGraphError>> {
    let mut walk = Walk::new(bootstrap, base);
    for root in roots {
        walk.visit(root, None);
    }
    if walk.errors.is_empty() {
        Ok(UpstreamGraph {
            edges: walk
                .directories
                .into_iter()
                .map(|(directory, visited)| {
                    let VisitedDirectory::Loaded(edges) = visited else {
                        unreachable!("a failed metadata load always records a finding");
                    };
                    (directory, CheckedUpstreamSources::new(edges))
                })
                .collect(),
        })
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
    base: Option<&CanonicalPath>,
) -> Result<CheckedUpstreamSources, Vec<UpstreamGraphError>> {
    walk_upstream_sources_report(directory, declarations, bootstrap, base)
        .into_checked()
        .map_err(|findings| findings.into_iter().map(|finding| finding.error).collect())
}

/// Retain static discovery authority for accepted direct directories while
/// collecting every failure with its root declaration's binding.
pub fn walk_upstream_sources_report<B: crate::resource::BindingAddress>(
    directory: &ResolvedPath,
    declarations: &[crate::parser::UpstreamState<B>],
    bootstrap: &UpstreamBootstrapContext,
    base: Option<&CanonicalPath>,
) -> UpstreamSourcesReport {
    let mut walk = Walk::new(bootstrap, base);
    walk.stack.push(directory.identity());
    let directory = directory.with_diagnostic_base(base);
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    for declaration in declarations {
        sources.extend(walk.visit_sources(&directory, std::slice::from_ref(declaration)));
        errors.extend(std::mem::take(&mut walk.errors).into_iter().map(|error| {
            UpstreamSourceFinding {
                binding: declaration.binding.to_string(),
                error,
            }
        }));
    }
    sources.sort_by(|left, right| left.binding().cmp(right.binding()));
    walk.stack.pop();
    UpstreamSourcesReport {
        sources: AcceptedUpstreamSources(sources),
        errors,
    }
}

enum VisitedDirectory {
    Loaded(Vec<UpstreamSourceIdentity>),
    Failed(Arc<crate::config_loader::ConfigurationLoadFailure>),
}

struct Walk<'a> {
    bootstrap: &'a UpstreamBootstrapContext,
    base: Option<&'a CanonicalPath>,
    directories: HashMap<CanonicalPath, VisitedDirectory>,
    reported_cycles: HashSet<Vec<CanonicalPath>>,
    stack: Vec<CanonicalPath>,
    errors: Vec<UpstreamGraphError>,
}

impl<'a> Walk<'a> {
    fn new(bootstrap: &'a UpstreamBootstrapContext, base: Option<&'a CanonicalPath>) -> Self {
        Self {
            bootstrap,
            base,
            directories: HashMap::new(),
            reported_cycles: HashSet::new(),
            stack: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn visit(&mut self, directory: &ResolvedPath, declaration: Option<UpstreamLoadDeclaration>) {
        let identity = directory.identity();
        if let Some(start) = self.stack.iter().position(|node| node == &identity) {
            let mut cycle = self.stack[start..].to_vec();
            cycle.push(identity);
            if self.reported_cycles.insert(cycle.clone()) {
                self.errors.push(UpstreamGraphError::Cycle(cycle));
            }
            return;
        }
        if let Some(visited) = self.directories.get(&identity) {
            if let VisitedDirectory::Failed(error) = visited
                && declaration.is_some()
            {
                self.errors.push(UpstreamGraphError::Load {
                    declaration,
                    error: Arc::clone(error),
                });
            }
            return;
        }
        let directory = directory.with_diagnostic_base(self.base);
        let loaded = match self.bootstrap.load_metadata_report(&directory) {
            Ok(loaded) => loaded,
            Err(error) => {
                let error = Arc::new(error);
                self.directories
                    .insert(identity, VisitedDirectory::Failed(Arc::clone(&error)));
                self.errors
                    .push(UpstreamGraphError::Load { declaration, error });
                return;
            }
        };
        self.stack.push(identity.clone());
        let edges = self.visit_sources(&directory, &loaded.parsed.upstream_states);
        self.stack.pop();
        self.directories
            .insert(identity, VisitedDirectory::Loaded(edges));
    }

    fn visit_sources<B: crate::resource::BindingAddress>(
        &mut self,
        directory: &ResolvedPath,
        declarations: &[crate::parser::UpstreamState<B>],
    ) -> Vec<UpstreamSourceIdentity> {
        let mut edges = Vec::new();
        for declaration in declarations {
            match UpstreamSourceIdentity::resolve_directory(declaration, directory) {
                Ok(edge) => {
                    self.visit(
                        edge.source(),
                        Some(UpstreamLoadDeclaration {
                            directory: directory.identity(),
                            binding: edge.binding().to_owned(),
                            source: declaration.source.clone(),
                        }),
                    );
                    if matches!(
                        self.directories.get(&edge.source().identity()),
                        Some(VisitedDirectory::Loaded(_))
                    ) {
                        edges.push(edge);
                    }
                }
                Err(UpstreamDirectoryError::Missing(error)) => {
                    self.errors.push(UpstreamGraphError::MissingSource(error))
                }
                Err(UpstreamDirectoryError::Resolution(error)) => self
                    .errors
                    .push(UpstreamGraphError::SourceResolution(error)),
            }
        }
        edges.sort_by(|left, right| left.binding().cmp(right.binding()));
        edges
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
        let graph =
            walk_upstream_graph(&[d.clone(), a.clone()], &bootstrap(), Some(&base)).unwrap();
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
        let errors = walk_upstream_graph(&[lead], &bootstrap(), Some(&base)).unwrap_err();
        assert_eq!(errors.len(), 1);
        let UpstreamGraphError::Cycle(nodes) = &errors[0] else {
            panic!("expected a cycle: {errors:?}");
        };
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes.first(), nodes.last());
        assert_eq!(
            errors[0].render(Some(&base)),
            "upstream_state cycle: x → y → x"
        );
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
        let errors = walk_upstream_graph(&[down], &bootstrap(), Some(&base)).unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors.iter().any(
            |e| e.render(Some(&base)) == "upstream_state 'empty': No .crn files found in empty"
        ));
        assert!(errors.iter().any(|e| e.render(Some(&base))
            == "upstream_state 'missing' in down: source '../missing' does not exist"));
    }

    #[test]
    fn upstream_graph_reports_failures_in_declaration_order() {
        let root = tempfile::tempdir().unwrap();
        let down = directory(
            root.path(),
            "down",
            "let z_missing = upstream_state { source = '../missing' }\nlet a_broken = upstream_state { source = '../broken' }\n",
        );
        directory(root.path(), "broken", "");
        fs::write(root.path().join("broken/main.crn"), "let =").unwrap();
        let base = CanonicalPath::new(root.path()).unwrap();
        let errors = walk_upstream_graph(&[down], &bootstrap(), Some(&base)).unwrap_err();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            matches!(&errors[0], UpstreamGraphError::MissingSource(error) if error.binding() == "z_missing"),
            "{errors:?}"
        );
        assert!(
            errors[1].render(Some(&base)).contains("a_broken"),
            "{errors:?}"
        );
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
        let errors =
            walk_upstream_graph(&[node.clone(), node], &bootstrap(), Some(&base)).unwrap_err();
        let rendered = errors
            .iter()
            .map(|error| error.render(Some(&base)))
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
        let errors = walk_upstream_graph(
            &[ResolvedPath::new(empty).unwrap()],
            &bootstrap(),
            Some(&base),
        )
        .unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].render(Some(&base)),
            "No .crn files found in empty"
        );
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
            .load_metadata(&broken.with_diagnostic_base(Some(&base)))
            .err()
            .unwrap();
        let errors = walk_upstream_graph(&[down], &bootstrap, Some(&base)).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].render(Some(&base)),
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
        let errors = walk_upstream_sources(&directory, &declarations, &bootstrap(), Some(&base))
            .expect_err("selected or saved declarations must include their root in cycle checking");
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].render(Some(&base)),
            "upstream_state cycle: node → node"
        );
    }
}
