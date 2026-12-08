//! Metadata-only traversal of `upstream_state` directory dependencies.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::paths::{CanonicalPath, ResolvedPath};
use crate::upstream_exports::{UpstreamBootstrapContext, UpstreamSourceIdentity};

/// Direct edges published only after every reachable directory passes the walk.
#[derive(Debug)]
pub struct UpstreamGraph {
    edges: HashMap<CanonicalPath, Vec<UpstreamSourceIdentity>>,
}

impl UpstreamGraph {
    /// Direct upstreams sorted by binding, retaining bindings to the same source.
    pub fn upstreams(&self, directory: &CanonicalPath) -> Option<&[UpstreamSourceIdentity]> {
        self.edges.get(directory).map(Vec::as_slice)
    }
}

#[derive(Debug)]
pub enum UpstreamGraphError {
    /// Only the cycle, rotated to its smallest identity and closed at the end.
    Cycle(Vec<CanonicalPath>),
    MissingSource {
        directory: CanonicalPath,
        binding: String,
        source_path: PathBuf,
    },
    SourceResolution {
        directory: CanonicalPath,
        binding: String,
        source_path: PathBuf,
        error: std::io::Error,
    },
    Load {
        binding: Option<String>,
        message: String,
    },
}

impl UpstreamGraphError {
    /// Render deps diagnostics without changing the loader's error messages.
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
            Self::MissingSource {
                directory,
                binding,
                source_path,
            } => format!(
                "upstream_state '{binding}' in {}: source '{}' does not exist",
                directory.render_relative_to(base),
                source_path.display(),
            ),
            Self::SourceResolution {
                directory,
                binding,
                source_path,
                error,
            } => format!(
                "upstream_state '{binding}' in {}: cannot resolve source '{}': {error}",
                directory.render_relative_to(base),
                source_path.display(),
            ),
            Self::Load {
                binding: Some(binding),
                message,
            } => format!("upstream_state '{binding}': {message}"),
            Self::Load { message, .. } => message.clone(),
        }
    }
}

/// Load roots and transitive upstream metadata without providers or backend I/O.
/// `base` is the canonical cwd used solely for normalized diagnostic labels.
pub fn walk_upstream_graph(
    roots: &[ResolvedPath],
    bootstrap: &UpstreamBootstrapContext,
    base: Option<&CanonicalPath>,
) -> Result<UpstreamGraph, Vec<UpstreamGraphError>> {
    let mut walk = Walk {
        bootstrap,
        base,
        edges: HashMap::new(),
        visited: HashSet::new(),
        reported_cycles: HashSet::new(),
        stack: Vec::new(),
        errors: Vec::new(),
    };
    for root in roots {
        walk.visit(root, None);
    }
    if walk.errors.is_empty() {
        Ok(UpstreamGraph { edges: walk.edges })
    } else {
        Err(walk.errors)
    }
}

struct Walk<'a> {
    bootstrap: &'a UpstreamBootstrapContext,
    base: Option<&'a CanonicalPath>,
    edges: HashMap<CanonicalPath, Vec<UpstreamSourceIdentity>>,
    visited: HashSet<CanonicalPath>,
    reported_cycles: HashSet<Vec<CanonicalPath>>,
    stack: Vec<CanonicalPath>,
    errors: Vec<UpstreamGraphError>,
}

impl Walk<'_> {
    fn visit(&mut self, directory: &ResolvedPath, binding: Option<&str>) {
        let identity = directory.identity();
        if let Some(start) = self.stack.iter().position(|node| node == &identity) {
            let cycle = normalize_cycle(self.stack[start..].to_vec());
            if self.reported_cycles.insert(cycle.clone()) {
                self.errors.push(UpstreamGraphError::Cycle(cycle));
            }
            return;
        }
        // Failed loads are visited too: repeated roots or diamond edges must
        // not duplicate the same loader diagnostic.
        if !self.visited.insert(identity.clone()) {
            return;
        }
        let directory = directory.with_diagnostic_base(self.base);
        let loaded = match self.bootstrap.load_metadata(&directory) {
            Ok(loaded) => loaded,
            Err(message) => {
                self.errors.push(UpstreamGraphError::Load {
                    binding: binding.map(str::to_owned),
                    message,
                });
                return;
            }
        };
        self.stack.push(identity.clone());
        let mut edges = Vec::new();
        for declaration in &loaded.parsed.upstream_states {
            match resolve_directory(declaration, &directory) {
                Ok(edge) => {
                    self.visit(edge.source(), Some(edge.binding()));
                    edges.push(edge);
                }
                Err(error) => self.errors.push(error),
            }
        }
        self.stack.pop();
        edges.sort_by(|left, right| left.binding().cmp(right.binding()));
        self.edges.insert(identity, edges);
    }
}

fn normalize_cycle(mut cycle: Vec<CanonicalPath>) -> Vec<CanonicalPath> {
    let start = cycle
        .iter()
        .enumerate()
        .min_by(|(_, left), (_, right)| left.cmp(right))
        .map(|(index, _)| index)
        .expect("a back edge always closes a nonempty cycle");
    cycle.rotate_left(start);
    cycle.push(cycle[0].clone());
    cycle
}

fn resolve_directory<B: crate::resource::BindingAddress>(
    declaration: &crate::parser::UpstreamState<B>,
    directory: &ResolvedPath,
) -> Result<UpstreamSourceIdentity, UpstreamGraphError> {
    let missing = || UpstreamGraphError::MissingSource {
        directory: directory.identity(),
        binding: declaration.binding.to_string(),
        source_path: declaration.source.clone(),
    };
    let resolved = UpstreamSourceIdentity::resolve(declaration, directory).and_then(|edge| {
        let is_directory = edge.source().metadata()?.is_dir();
        Ok((edge, is_directory))
    });
    match resolved {
        Ok((edge, true)) => Ok(edge),
        Ok((_, false)) => Err(missing()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(missing()),
        Err(error) => Err(UpstreamGraphError::SourceResolution {
            directory: directory.identity(),
            binding: declaration.binding.to_string(),
            source_path: declaration.source.clone(),
            error,
        }),
    }
}
