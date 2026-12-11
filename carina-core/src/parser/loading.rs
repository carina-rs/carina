//! Command-specific syntax readers that do not evaluate configuration values.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config_loader::{DeclarationOccurrence, DuplicateDeclaration};
use crate::resource::RelativeBindingName;

use super::blocks::backend::parse_upstream_state_expr;
use super::grammar::ParserBindingName;
use super::util::unwrap_to_primary;
use super::{
    DeclarationLocation, ParseError, ParseErrorLeaf, Rule, UpstreamState, preprocess_file,
};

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
    let files = sources
        .iter()
        .map(|(path, source)| {
            preprocess_file(source)
                .map(|file| (path, file))
                .map_err(|error| error.in_file(path))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Retain borrowing pairs until every file passes syntax parsing, then
    // decode only the upstream declarations.
    let syntax = files
        .iter()
        .map(|(path, file)| {
            file.parse()
                .map(|pairs| (path.as_path(), file, pairs))
                .map_err(|error| error.in_file(path.as_path()))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut upstreams = Vec::new();
    let mut occurrences: BTreeMap<String, Vec<DeclarationOccurrence>> = BTreeMap::new();
    for (path, file, pairs) in syntax {
        let mut bindings = HashSet::new();
        for declaration in pairs
            .flat_map(|pair| pair.into_inner())
            .filter(|pair| pair.as_rule() == Rule::statement)
            .flat_map(|pair| pair.into_inner())
            .filter(|pair| pair.as_rule() == Rule::let_binding)
        {
            let mut parts = declaration.into_inner();
            let name_pair = parts.next().expect("let binding name");
            let name = ParserBindingName::from_let_binding_pair(name_pair.clone()).into_string();
            if name == "_" {
                continue;
            }
            let rhs = parts.next().expect("let binding value");
            let Some(primary) = unwrap_to_primary(rhs) else {
                continue;
            };
            let value = primary.into_inner().next().expect("primary value");
            if value.as_rule() != Rule::upstream_state_expr {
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
