//! `import { ... }`, `removed { ... }`, and `moved { ... }` block parsers.
//!
//! Extracted from `parser/mod.rs` per #2263 (part 2/2).

use std::path::Path;

use crate::parser::ParseErrorLeaf;
use crate::parser::ParsedValue as Value;
use crate::parser::ParserStateBlock as StateBlock;
use crate::parser::Rule;
use crate::parser::ast::{MovedAddresses, StateBlockAddress};
use crate::parser::context::first_inner;
use crate::parser::error::ParseError;
use crate::parser::expressions::string_literal::parse_string_value;
use crate::parser::util::parse_state_block_address;
use crate::parser::{DeclarationLocation, ParseContext, PreprocessedFile};

/// Parse an import state block
pub(in crate::parser) fn parse_import_state_block(
    pair: pest::iterators::Pair<Rule>,
    ctx: &ParseContext,
    file: &PreprocessedFile,
    source_file: &Path,
) -> Result<StateBlock, ParseError> {
    let mut to: Option<StateBlockAddress> = None;
    let mut to_location: Option<DeclarationLocation> = None;
    let mut id: Option<Value> = None;

    for attr in pair.into_inner() {
        if attr.as_rule() == Rule::import_state_attr {
            let inner = first_inner(attr, "import attribute", "import block")?;
            match inner.as_rule() {
                Rule::import_to_attr => {
                    let addr = first_inner(inner, "resource address", "import to")?;
                    to_location = Some(DeclarationLocation::from_pair(&addr, file, source_file));
                    to = Some(parse_state_block_address(addr)?);
                }
                Rule::import_id_attr => {
                    // carina#3329: import IDs allow interpolation, unlike
                    // state-block addresses parsed by `parse_string_literal`.
                    let str_pair = first_inner(inner, "string", "import id")?;
                    id = Some(parse_string_value(str_pair, ctx)?);
                }
                _ => {}
            }
        }
    }

    let to = to.ok_or_else(|| {
        ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: "import block requires 'to' attribute".to_string(),
        })
    })?;
    let id = id.ok_or_else(|| {
        ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: "import block requires 'id' attribute".to_string(),
        })
    })?;

    Ok(StateBlock::Import {
        to,
        to_location: Some(to_location.expect("parsed import.to address has a source location")),
        id,
    })
}

/// Parse a removed block
pub(in crate::parser) fn parse_removed_block(
    pair: pest::iterators::Pair<Rule>,
) -> Result<StateBlock, ParseError> {
    let mut from: Option<StateBlockAddress> = None;

    for attr in pair.into_inner() {
        if attr.as_rule() == Rule::removed_attr {
            let addr = first_inner(attr, "resource address", "removed from")?;
            from = Some(parse_state_block_address(addr)?);
        }
    }

    let from = from.ok_or_else(|| {
        ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: "removed block requires 'from' attribute".to_string(),
        })
    })?;

    Ok(StateBlock::Removed { from })
}

/// Parse a moved block
pub(in crate::parser) fn parse_moved_block(
    pair: pest::iterators::Pair<Rule>,
    file: &PreprocessedFile,
    source_file: &Path,
) -> Result<StateBlock, ParseError> {
    let mut from: Option<StateBlockAddress> = None;
    let mut to: Option<StateBlockAddress> = None;
    let mut to_location: Option<DeclarationLocation> = None;

    for attr in pair.into_inner() {
        if attr.as_rule() == Rule::moved_attr {
            let inner = first_inner(attr, "moved attribute", "moved block")?;
            match inner.as_rule() {
                Rule::moved_from_attr => {
                    let addr = first_inner(inner, "resource address", "moved from")?;
                    from = Some(parse_state_block_address(addr)?);
                }
                Rule::moved_to_attr => {
                    let addr = first_inner(inner, "resource address", "moved to")?;
                    to_location = Some(DeclarationLocation::from_pair(&addr, file, source_file));
                    to = Some(parse_state_block_address(addr)?);
                }
                _ => {}
            }
        }
    }

    let from = from.ok_or_else(|| {
        ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: "moved block requires 'from' attribute".to_string(),
        })
    })?;
    let to = to.ok_or_else(|| {
        ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: "moved block requires 'to' attribute".to_string(),
        })
    })?;

    if from.provider != to.provider || from.resource_type != to.resource_type {
        return Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line: 0,
            message: format!(
                "moved block requires 'from' and 'to' to use the same provider and resource type (got '{}' and '{}'); a provider or resource type change is not a move. Remove the moved block and let the plan delete and create the resource, or use 'removed' and 'import' to preserve the existing cloud resource",
                from.display_type(),
                to.display_type(),
            ),
        }));
    }

    Ok(StateBlock::Moved {
        addresses: MovedAddresses::new(from.provider, from.resource_type, from.name, to.name)
            .with_to_location(to_location.expect("parsed moved.to address has a source location")),
    })
}
