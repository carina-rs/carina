//! Metadata-only upstream traversal. Only a successful walk can publish edges.

use std::collections::HashMap;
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
#[derive(Debug, Clone)]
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

/// A report retains discovery authority for accepted directories. Backend
/// authority requires every selected source's transitive walk to be successful.
#[derive(Debug, Clone)]
pub struct UpstreamSourcesReport {
    sources: AcceptedUpstreamSources,
    errors: Vec<UpstreamSourceFinding>,
    checks: Vec<DirectSourceCheck>,
}

#[derive(Debug, Clone)]
struct DirectSourceCheck {
    binding: String,
    sources: Vec<UpstreamSourceIdentity>,
    errors: Vec<Arc<UpstreamGraphError>>,
}

/// The direct declaration that led the shared walk to a failure. Consumers
/// can retain construction-time provider context even for a transitive error.
#[derive(Debug, Clone)]
pub struct UpstreamSourceFinding {
    binding: String,
    error: Arc<UpstreamGraphError>,
}

impl UpstreamSourceFinding {
    pub fn into_parts(self) -> (String, UpstreamGraphError) {
        (self.binding, self.error.as_ref().clone())
    }
}

impl UpstreamSourcesReport {
    pub fn accepted(&self) -> &AcceptedUpstreamSources {
        &self.sources
    }

    pub fn findings(&self) -> impl Iterator<Item = &UpstreamGraphError> {
        self.errors.iter().map(|finding| finding.error.as_ref())
    }

    /// Select backend authority from this exact walk, retaining failures even
    /// when a failed directory was first reached through another declaration.
    pub fn checked_for(
        &self,
        mut selected: impl FnMut(&str) -> bool,
    ) -> Result<CheckedUpstreamSources, Vec<UpstreamSourceFinding>> {
        let mut sources = Vec::new();
        let mut errors: Vec<UpstreamSourceFinding> = Vec::new();
        for check in &self.checks {
            if !selected(&check.binding) {
                continue;
            }
            sources.extend(check.sources.iter().cloned());
            for error in &check.errors {
                if !errors
                    .iter()
                    .any(|finding| Arc::ptr_eq(&finding.error, error))
                {
                    errors.push(UpstreamSourceFinding {
                        binding: check.binding.clone(),
                        error: Arc::clone(error),
                    });
                }
            }
        }
        if errors.is_empty() {
            sources.sort_by(|left, right| left.binding().cmp(right.binding()));
            Ok(CheckedUpstreamSources::new(sources))
        } else {
            Err(errors)
        }
    }

    pub fn into_parts(self) -> (AcceptedUpstreamSources, Vec<UpstreamGraphError>) {
        (
            self.sources,
            self.errors
                .into_iter()
                .map(|finding| finding.error.as_ref().clone())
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

#[derive(Debug, Clone)]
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

#[derive(Debug, Clone)]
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

/// One presentation for a walk finding, retaining its typed cause and optional
/// direct declaration. Structured reports use `message` and `location`; text
/// commands use Display, which adds only the declaration's location prefix.
#[derive(Debug, Clone)]
pub struct UpstreamGraphDiagnostic {
    finding: UpstreamGraphError,
    base: Option<CanonicalPath>,
    location: Option<crate::parser::DeclarationLocation>,
}

impl UpstreamGraphDiagnostic {
    pub fn new(
        finding: UpstreamGraphError,
        base: Option<&CanonicalPath>,
        location: Option<crate::parser::DeclarationLocation>,
    ) -> Self {
        Self {
            finding,
            base: base.cloned(),
            location,
        }
    }

    pub fn finding(&self) -> &UpstreamGraphError {
        &self.finding
    }

    pub fn location(&self) -> Option<&crate::parser::DeclarationLocation> {
        self.location.as_ref()
    }

    pub fn message(&self) -> String {
        let base = self.base.as_ref();
        match &self.finding {
            UpstreamGraphError::Cycle(nodes) => format!(
                "upstream_state cycle: {}",
                nodes
                    .iter()
                    .map(|node| node.render_relative_to(base))
                    .collect::<Vec<_>>()
                    .join(" → ")
            ),
            UpstreamGraphError::MissingSource(error) => error.render(base),
            UpstreamGraphError::SourceResolution(error) => {
                error.clone().with_diagnostic_base(base).to_string()
            }
            UpstreamGraphError::Load {
                declaration: Some(declaration),
                error,
            } => format!(
                "upstream_state '{}' in {}: {error}",
                declaration.binding(),
                declaration.directory().render_relative_to(base),
            ),
            UpstreamGraphError::Load {
                declaration: None,
                error,
            } => error.to_string(),
        }
    }
}

impl std::fmt::Display for UpstreamGraphDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = self.message();
        match &self.location {
            Some(location) => write!(
                f,
                "{}",
                crate::parser::Located::new(location.clone(), message)
            ),
            None => f.write_str(&message),
        }
    }
}

// Display includes all cause detail once; `finding` retains the typed cause.
impl std::error::Error for UpstreamGraphDiagnostic {}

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
        let _ = walk.visit(root, None);
    }
    if walk.errors.is_empty() {
        Ok(UpstreamGraph {
            edges: walk
                .directories
                .into_iter()
                .map(|(directory, visited)| {
                    let VisitedDirectory::Loaded { edges, .. } = visited else {
                        unreachable!("a failed metadata load always records a finding");
                    };
                    (directory, CheckedUpstreamSources::new(edges))
                })
                .collect(),
        })
    } else {
        Err(walk
            .errors
            .into_iter()
            .map(|error| error.as_ref().clone())
            .collect())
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
        .map_err(|findings| {
            findings
                .into_iter()
                .map(|finding| finding.into_parts().1)
                .collect()
        })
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
    let mut errors: Vec<UpstreamSourceFinding> = Vec::new();
    let mut checks = Vec::new();
    for declaration in declarations {
        let (accepted, failures) =
            walk.visit_sources(&directory, std::slice::from_ref(declaration));
        checks.push(DirectSourceCheck {
            binding: declaration.binding.to_string(),
            sources: accepted.clone(),
            errors: failures.clone(),
        });
        sources.extend(accepted);
        for error in failures {
            if !errors
                .iter()
                .any(|finding| Arc::ptr_eq(&finding.error, &error))
            {
                errors.push(UpstreamSourceFinding {
                    binding: declaration.binding.to_string(),
                    error,
                });
            }
        }
        walk.errors.clear();
    }
    sources.sort_by(|left, right| left.binding().cmp(right.binding()));
    walk.stack.pop();
    UpstreamSourcesReport {
        sources: AcceptedUpstreamSources(sources),
        errors,
        checks,
    }
}

enum VisitedDirectory {
    Loaded {
        edges: Vec<UpstreamSourceIdentity>,
        errors: Vec<Arc<UpstreamGraphError>>,
    },
    Failed(Arc<crate::config_loader::ConfigurationLoadFailure>),
}

struct Walk<'a> {
    bootstrap: &'a UpstreamBootstrapContext,
    base: Option<&'a CanonicalPath>,
    directories: HashMap<CanonicalPath, VisitedDirectory>,
    reported_cycles: HashMap<Vec<CanonicalPath>, Arc<UpstreamGraphError>>,
    stack: Vec<CanonicalPath>,
    errors: Vec<Arc<UpstreamGraphError>>,
}

impl<'a> Walk<'a> {
    fn new(bootstrap: &'a UpstreamBootstrapContext, base: Option<&'a CanonicalPath>) -> Self {
        Self {
            bootstrap,
            base,
            directories: HashMap::new(),
            reported_cycles: HashMap::new(),
            stack: Vec::new(),
            errors: Vec::new(),
        }
    }

    fn visit(
        &mut self,
        directory: &ResolvedPath,
        declaration: Option<UpstreamLoadDeclaration>,
    ) -> Vec<Arc<UpstreamGraphError>> {
        let identity = directory.identity();
        if let Some(start) = self.stack.iter().position(|node| node == &identity) {
            let mut cycle = self.stack[start..].to_vec();
            cycle.push(identity);
            if let Some(error) = self.reported_cycles.get(&cycle) {
                return vec![Arc::clone(error)];
            }
            let error = Arc::new(UpstreamGraphError::Cycle(cycle.clone()));
            self.reported_cycles.insert(cycle, Arc::clone(&error));
            self.errors.push(Arc::clone(&error));
            return vec![error];
        }
        if let Some(visited) = self.directories.get(&identity) {
            return match visited {
                VisitedDirectory::Loaded { errors, .. } => errors.clone(),
                VisitedDirectory::Failed(error) => {
                    let is_root = declaration.is_none();
                    let finding = Arc::new(UpstreamGraphError::Load {
                        declaration,
                        error: Arc::clone(error),
                    });
                    // An explicitly requested root owns its load failure, even
                    // if an upstream edge reached it first. Keep one report in
                    // place, with wording independent of root argument order.
                    if is_root
                        && let Some(recorded) = self.errors.iter_mut().find(|recorded| {
                            matches!(recorded.as_ref(), UpstreamGraphError::Load { error: known, .. } if Arc::ptr_eq(known, error))
                        })
                    {
                        *recorded = Arc::clone(&finding);
                    }
                    vec![finding]
                }
            };
        }
        let directory = directory.with_diagnostic_base(self.base);
        let loaded = match self.bootstrap.load_metadata_report(&directory) {
            Ok(loaded) => loaded,
            Err(error) => {
                let failure = Arc::new(error);
                let error = Arc::new(UpstreamGraphError::Load {
                    declaration,
                    error: Arc::clone(&failure),
                });
                self.directories
                    .insert(identity, VisitedDirectory::Failed(failure));
                self.errors.push(Arc::clone(&error));
                return vec![error];
            }
        };
        self.stack.push(identity.clone());
        let (edges, errors) = self.visit_sources(&directory, &loaded.parsed.upstream_states);
        self.stack.pop();
        self.directories.insert(
            identity,
            VisitedDirectory::Loaded {
                edges,
                errors: errors.clone(),
            },
        );
        errors
    }

    fn visit_sources<B: crate::resource::BindingAddress>(
        &mut self,
        directory: &ResolvedPath,
        declarations: &[crate::parser::UpstreamState<B>],
    ) -> (Vec<UpstreamSourceIdentity>, Vec<Arc<UpstreamGraphError>>) {
        let mut edges = Vec::new();
        let mut errors = Vec::new();
        for declaration in declarations {
            match UpstreamSourceIdentity::resolve_directory(declaration, directory) {
                Ok(edge) => {
                    let failures = self.visit(
                        edge.source(),
                        Some(UpstreamLoadDeclaration {
                            directory: directory.identity(),
                            binding: edge.binding().to_owned(),
                            source: declaration.source.clone(),
                        }),
                    );
                    for error in failures {
                        if !errors.iter().any(|known| Arc::ptr_eq(known, &error)) {
                            errors.push(error);
                        }
                    }
                    if matches!(
                        self.directories.get(&edge.source().identity()),
                        Some(VisitedDirectory::Loaded { .. })
                    ) {
                        edges.push(edge);
                    }
                }
                Err(UpstreamDirectoryError::Missing(error)) => {
                    let error = Arc::new(UpstreamGraphError::MissingSource(error));
                    self.errors.push(Arc::clone(&error));
                    errors.push(error);
                }
                Err(UpstreamDirectoryError::Resolution(error)) => {
                    let error = Arc::new(UpstreamGraphError::SourceResolution(error));
                    self.errors.push(Arc::clone(&error));
                    errors.push(error);
                }
            }
        }
        edges.sort_by(|left, right| left.binding().cmp(right.binding()));
        (edges, errors)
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

    fn message(finding: &UpstreamGraphError, base: &CanonicalPath) -> String {
        UpstreamGraphDiagnostic::new(finding.clone(), Some(base), None).message()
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
            message(&errors[0], &base),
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
        assert!(
            errors.iter().any(|e| message(e, &base)
                == "upstream_state 'empty' in down: No .crn files found in empty")
        );
        assert!(errors.iter().any(|e| message(e, &base)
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
            message(&errors[1], &base).contains("a_broken"),
            "{errors:?}"
        );
    }

    #[test]
    fn upstream_graph_reports_each_failed_directory_once_in_both_root_orders() {
        let root = tempfile::tempdir().unwrap();
        let broken = directory(root.path(), "broken", "");
        fs::write(root.path().join("broken/main.crn"), "let =").unwrap();
        let down = directory(
            root.path(),
            "down",
            "let first = upstream_state { source = '../broken' }\nlet second = upstream_state { source = '../broken' }\n",
        );
        let base = CanonicalPath::new(root.path()).unwrap();
        let mut messages = Vec::new();
        for roots in [
            [broken.clone(), down.clone()],
            [down.clone(), broken.clone()],
        ] {
            let errors = walk_upstream_graph(&roots, &bootstrap(), Some(&base)).unwrap_err();
            assert_eq!(errors.len(), 1, "{errors:?}");
            messages.push(message(&errors[0], &base));
        }
        assert_eq!(messages[0], messages[1]);
    }

    #[test]
    fn upstream_graph_selected_checks_retain_shared_failures_and_allow_unrelated_sources() {
        let root = tempfile::tempdir().unwrap();
        let down = directory(
            root.path(),
            "down",
            "let first = upstream_state { source = '../broken' }\nlet second = upstream_state { source = '../broken' }\nlet good = upstream_state { source = '../good' }\n",
        );
        directory(root.path(), "broken", "");
        fs::write(root.path().join("broken/main.crn"), "let =").unwrap();
        let good = directory(root.path(), "good", "");
        let bootstrap = bootstrap();
        let loaded = bootstrap.load_metadata_report(&down).unwrap();
        let report =
            walk_upstream_sources_report(&down, &loaded.parsed.upstream_states, &bootstrap, None);
        assert_eq!(report.clone().into_parts().1.len(), 2);
        let errors = report
            .checked_for(|binding| binding == "second")
            .unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors.into_iter().next().unwrap().into_parts().0, "second");
        let checked = report.checked_for(|binding| binding == "good").unwrap();
        assert_eq!(checked.len(), 1);
        assert_eq!(checked[0].source().identity(), good.identity());
        assert!(report.checked_for(|_| true).is_err());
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
            .map(|error| message(error, &base))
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
        assert_eq!(message(&errors[0], &base), "No .crn files found in empty");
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
        let loader_message = bootstrap
            .load_metadata(&broken.with_diagnostic_base(Some(&base)))
            .err()
            .unwrap();
        let errors = walk_upstream_graph(&[down], &bootstrap, Some(&base)).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            message(&errors[0], &base),
            format!("upstream_state 'broken' in down: {loader_message}")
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
            message(&errors[0], &base),
            "upstream_state cycle: node → node"
        );
    }
}
