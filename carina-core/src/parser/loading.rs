//! Command-specific loading readers. Deps is syntax-only; init evaluates only
//! its checked backend slice.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pest::iterators::Pairs;

use crate::config_loader::{DeclarationOccurrence, DuplicateDeclaration};
use crate::resource::RelativeBindingName;

use super::blocks::backend::parse_upstream_state_expr;
use super::grammar::ParserBindingName;
use super::util::unwrap_to_primary;
use super::{
    DeclarationLocation, ParseError, ParseErrorLeaf, Rule, UpstreamState, preprocess_file,
};

mod init;
pub use init::{BackendValueNotKnown, InitConfiguration};
pub(crate) use init::{InitParseFailure, parse_init_loading_configuration};

fn preprocess_loading_sources(
    sources: &[(PathBuf, String)],
) -> Result<Vec<(&Path, Arc<super::PreprocessedFile>)>, ParseError> {
    sources
        .iter()
        .map(|(path, source)| {
            preprocess_file(source)
                .map(|file| (path.as_path(), Arc::new(file)))
                .map_err(|error| error.in_file(path))
        })
        .collect()
}

struct LoadingSyntaxFile<'a> {
    path: &'a Path,
    file: &'a Arc<super::PreprocessedFile>,
    pairs: Pairs<'a, Rule>,
}

fn parse_loading_syntax<'a>(
    files: &'a [(&Path, Arc<super::PreprocessedFile>)],
) -> Result<Vec<LoadingSyntaxFile<'a>>, ParseError> {
    // Complete the syntax pass before decoding any command-specific metadata.
    files
        .iter()
        .map(|(path, file)| {
            file.parse()
                .map(|pairs| LoadingSyntaxFile { path, file, pairs })
                .map_err(|error| error.in_file(*path))
        })
        .collect()
}

/// Only literal upstream sources, admitted from all immediate directory files.
/// Construction is restricted to the deps syntax reader.
#[derive(Debug)]
pub struct DepsConfiguration {
    upstreams: Vec<UpstreamState<RelativeBindingName>>,
}

impl DepsConfiguration {
    pub fn upstreams(&self) -> &[UpstreamState<RelativeBindingName>] {
        &self.upstreams
    }

    pub fn into_upstreams(self) -> Vec<UpstreamState<RelativeBindingName>> {
        self.upstreams
    }
}

#[derive(Debug)]
pub(crate) enum DepsParseFailure {
    Parse(ParseError),
    Duplicate(DuplicateDeclaration),
}

impl From<ParseError> for DepsParseFailure {
    fn from(error: ParseError) -> Self {
        Self::Parse(error)
    }
}

pub(crate) fn parse_deps_configuration(
    sources: &[(PathBuf, String)],
) -> Result<DepsConfiguration, DepsParseFailure> {
    let files = preprocess_loading_sources(sources)?;
    let syntax = parse_loading_syntax(&files)?;

    let mut upstreams = Vec::new();
    let mut occurrences: BTreeMap<String, Vec<DeclarationOccurrence>> = BTreeMap::new();
    for LoadingSyntaxFile { path, file, pairs } in syntax {
        let mut bindings = HashSet::new();
        for declaration in pairs
            .flat_map(|pair| pair.into_inner())
            .filter(|pair| pair.as_rule() == Rule::statement)
            .flat_map(|pair| pair.into_inner())
        {
            let upstream_value = if declaration.as_rule() == Rule::let_binding {
                declaration
                    .clone()
                    .into_inner()
                    .nth(1)
                    .and_then(unwrap_to_primary)
                    .and_then(|primary| primary.into_inner().next())
                    .filter(|value| value.as_rule() == Rule::upstream_state_expr)
            } else {
                None
            };
            // Inspect every subtree, including children of an admitted value.
            // This validates placement without lowering ordinary expressions.
            for value in declaration
                .clone()
                .into_inner()
                .flatten()
                .filter(|value| value.as_rule() == Rule::upstream_state_expr)
            {
                if upstream_value
                    .as_ref()
                    .is_none_or(|upstream| upstream.as_span() != value.as_span())
                {
                    return Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                        line: file.original_position(value.as_span().start()).line(),
                        message: "upstream_state must be the whole value of a top-level let"
                            .to_owned(),
                    })
                    .in_file(path)
                    .into());
                }
            }
            let Some(value) = upstream_value else {
                continue;
            };
            let name_pair = declaration.into_inner().next().expect("let binding name");
            let name = ParserBindingName::from_let_binding_pair(name_pair.clone()).into_string();
            if name == "_" {
                continue;
            }
            let line = file.original_position(value.as_span().start()).line();
            let upstream = parse_upstream_state_expr(value, &name, file)
                .map_err(|error| error.in_file(path))?;
            if !bindings.insert(name.clone()) {
                return Err(
                    ParseError::Leaf(ParseErrorLeaf::DuplicateBinding { name, line })
                        .in_file(path)
                        .into(),
                );
            }
            occurrences
                .entry(name)
                .or_default()
                .push(DeclarationOccurrence::binding(
                    path.file_name().map_or(path, Path::new),
                    DeclarationLocation::from_pair(&name_pair, file, path),
                ));
            upstreams.push(upstream);
        }
    }
    if let Some(duplicate) = occurrences
        .into_iter()
        .find_map(|(name, occurrences)| DuplicateDeclaration::new(name, occurrences))
    {
        return Err(DepsParseFailure::Duplicate(duplicate));
    }
    Ok(DepsConfiguration { upstreams })
}
