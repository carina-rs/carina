//! The single inline entry writer, including typed and defaulted entries.

use super::super::cst::{CstChild, CstNode, NodeKind, Token};
use super::super::format::Formatter;

struct KeyValueParts<'a> {
    prefix: Option<&'a Token>,
    key: &'a Token,
    write_key: bool,
    head: &'a [CstChild],
    value: Option<&'a CstChild>,
}

impl<'a> KeyValueParts<'a> {
    fn new(node: &'a CstNode) -> Self {
        let binding = matches!(node.kind, NodeKind::LetBinding | NodeKind::LocalBinding);
        let key_index = usize::from(binding);
        let CstChild::Token(key) = &node.children[key_index] else {
            unreachable!("entry has a key")
        };
        let end = node.children.len()
            - usize::from(
                node.kind == NodeKind::MapEntry
                    && matches!(node.children.last(), Some(CstChild::Token(token)) if token.text == ","),
            );
        let equals = node
            .children
            .iter()
            .position(|child| matches!(child, CstChild::Token(token) if token.text == "="));
        let value_index = if let Some(equals) = equals {
            Some(equals + 1)
        } else {
            node.children.iter().position(|child| match child {
                CstChild::Node(block) => block.kind == NodeKind::ArgumentsParamBlock,
                _ => false,
            })
        };
        let prefix = if binding {
            match &node.children[0] {
                CstChild::Token(token) => Some(token),
                _ => unreachable!(),
            }
        } else {
            None
        };
        Self {
            prefix,
            key,
            // Preserve the existing keyword-as-name filters (#4915).
            write_key: !((binding && key.text == "let")
                || (node.kind == NodeKind::ArgumentsParam && key.text == "arguments")
                || (matches!(
                    node.kind,
                    NodeKind::AttributesParam | NodeKind::ExportsParam
                ) && key.text == "attributes")),
            head: &node.children[key_index + 1..value_index.unwrap_or(end)],
            value: value_index.map(|i| &node.children[i]),
        }
    }
}

impl Formatter {
    pub(super) fn entry_node(node: &CstNode) -> &CstNode {
        if node.kind == NodeKind::WaitAttr {
            let Some(CstChild::Node(inner)) = node.children.first() else {
                unreachable!("wait attribute wrapper")
            };
            inner
        } else {
            node
        }
    }

    pub(super) fn is_entry(node: &CstNode) -> bool {
        matches!(
            Self::entry_node(node).kind,
            NodeKind::LetBinding
                | NodeKind::LocalBinding
                | NodeKind::Attribute
                | NodeKind::MapEntry
                | NodeKind::ArgumentsParam
                | NodeKind::AttributesParam
                | NodeKind::ExportsParam
                | NodeKind::ValidationBlockAttr
                | NodeKind::FnParam
                | NodeKind::ImportToAttr
                | NodeKind::ImportIdAttr
                | NodeKind::RemovedFromAttr
                | NodeKind::MovedFromAttr
                | NodeKind::MovedToAttr
                | NodeKind::WaitUntilAttr
                | NodeKind::WaitTimeoutAttr
                | NodeKind::WaitDependsOnAttr
                | NodeKind::ArgumentsParamAttr
        ) && !Self::has_braces(Self::entry_node(node))
    }

    pub(in crate::formatter) fn format_entry(&mut self, node: &CstNode, align_to: usize) {
        let node = Self::entry_node(node);
        let parts = KeyValueParts::new(node);
        let has_head_line_comment = self
            .writer
            .gap(
                parts
                    .prefix
                    .map_or(parts.key.span.start, |token| token.span.start),
                parts.value.map_or_else(|| node.end(), CstChild::start),
            )
            .comments
            .iter()
            .any(|c| c.line);
        if let Some(prefix) = parts.prefix {
            self.token(prefix);
            self.writer.space();
        }
        if parts.write_key {
            self.token(parts.key);
        }
        let symbol = parts.head.iter().find_map(|child| match child {
            CstChild::Token(token) if matches!(token.text.as_str(), ":" | "=") => Some(token),
            _ => None,
        });
        if let Some(symbol) = symbol
            && self
                .writer
                .gap(parts.key.span.end, symbol.span.start)
                .comments
                .is_empty()
        {
            self.writer.padding(
                align_to.saturating_sub(if parts.write_key {
                    parts.key.text.len()
                } else {
                    0
                }) + usize::from(symbol.text == "="),
            );
        }
        for child in parts.head {
            match child {
                CstChild::Token(token) if token.text == "=" => {
                    self.writer.space();
                    self.token(token);
                    self.writer.space();
                }
                CstChild::Token(token) if token.text == ":" => {
                    self.token(token);
                    self.writer.space();
                }
                _ => self.format_child(child),
            }
        }
        if let Some(value) = parts.value {
            if node.kind == NodeKind::Attribute {
                self.attr_stack.push(parts.key.text.clone());
            }
            // Flush at the entry's base indent before switching to the value
            // indent, so every head continuation uses entry + 1, never + 2.
            self.writer.inline_before(value.start());
            if has_head_line_comment {
                self.writer.indent_more();
            }
            self.format_child(value);
            if has_head_line_comment {
                self.writer.indent_less();
            }
            if node.kind == NodeKind::Attribute {
                self.attr_stack.pop();
            }
        }
    }
}
