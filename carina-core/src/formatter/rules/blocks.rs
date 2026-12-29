//! One brace-block writer for every statement, expression, and body kind.

use super::super::cst::{CstChild, CstNode, NodeKind, Token};
use super::super::format::Formatter;
use super::super::writer::{BlankLines, BlockGap};

impl Formatter {
    pub(in crate::formatter) fn format_block_node(&mut self, node: &CstNode) {
        let open_index = node
            .children
            .iter()
            .position(|child| matches!(child, CstChild::Token(token) if token.text == "{"))
            .expect("block has an opening brace");
        let close_index = node
            .children
            .iter()
            .rposition(|child| matches!(child, CstChild::Token(token) if token.text == "}"))
            .expect("block has a closing brace");
        let CstChild::Token(open) = &node.children[open_index] else {
            unreachable!()
        };
        let CstChild::Token(close) = &node.children[close_index] else {
            unreachable!()
        };
        let head = &node.children[..open_index];
        self.format_block_head(head, node.kind);
        if let Some(last) = head.last() {
            self.writer.block_boundary_gap(last.end(), open.span.start);
        } else if node.kind != NodeKind::Map {
            self.writer.space();
        }
        let style = if node.kind == NodeKind::Map {
            BlankLines::Map
        } else {
            BlankLines::AsWritten
        };
        let compact_empty = matches!(
            node.kind,
            NodeKind::Map
                | NodeKind::UseExpr
                | NodeKind::ModuleCall
                | NodeKind::AnonymousResource
                | NodeKind::ResourceExpr
                | NodeKind::ReadResourceExpr
                | NodeKind::UpstreamStateExpr
                | NodeKind::ProviderExpr
                | NodeKind::NestedBlock
        );
        let name = if node.kind == NodeKind::NestedBlock {
            node.children
                .first()
                .and_then(CstChild::first_token)
                .map(|token| token.text.clone())
        } else {
            None
        };
        if let Some(name) = &name {
            self.block_stack.push(name.clone());
        }
        self.format_block(
            open,
            &node.children[open_index + 1..close_index],
            close,
            style,
            compact_empty,
        );
        if name.is_some() {
            self.block_stack.pop();
        }
        for suffix in &node.children[close_index + 1..] {
            self.writer
                .block_boundary_gap(close.span.end, suffix.start());
            self.format_child(suffix);
        }
    }

    fn format_block_head(&mut self, children: &[CstChild], kind: NodeKind) {
        for (i, child) in children.iter().enumerate() {
            match child {
                CstChild::Token(token) => {
                    // Retain the existing keyword-as-name handling (#4915).
                    if i == 1
                        && matches!(
                            kind,
                            NodeKind::ProviderBlock
                                | NodeKind::ProviderExpr
                                | NodeKind::BackendBlock
                                | NodeKind::WaitExpr
                                | NodeKind::FnDef
                        )
                        && children[0]
                            .first_token()
                            .is_some_and(|first| first.text == token.text)
                    {
                        continue;
                    }
                    // The old fn formatter omits a trailing parameter comma.
                    if kind == NodeKind::FnDef
                        && token.text == ","
                        && matches!(children.get(i + 1), Some(CstChild::Token(next)) if next.text == ")")
                    {
                        continue;
                    }
                    let in_keyword = kind == NodeKind::ForExpr && token.text == "in";
                    if in_keyword {
                        self.writer.space();
                    }
                    self.token(token);
                    let keyword_head = i == 0
                        && !matches!(
                            kind,
                            NodeKind::Map
                                | NodeKind::ArgumentsParamBlock
                                | NodeKind::ModuleCall
                                | NodeKind::AnonymousResource
                                | NodeKind::ResourceExpr
                                | NodeKind::NestedBlock
                        );
                    if keyword_head || in_keyword || matches!(token.text.as_str(), ":" | ",") {
                        self.writer.space();
                    }
                }
                CstChild::Node(node) => self.format_node(node),
            }
        }
    }

    fn format_block(
        &mut self,
        open: &Token,
        children: &[CstChild],
        close: &Token,
        style: BlankLines,
        compact_empty: bool,
    ) {
        let items: Vec<_> = children
            .iter()
            .filter(|child| !matches!(child, CstChild::Token(token) if token.text == ","))
            .collect();
        let has_comments = !self
            .writer
            .gap(open.span.end, close.span.start)
            .comments
            .is_empty();
        self.token(open);
        if items.is_empty() && !has_comments && compact_empty {
            self.token(close);
            return;
        }

        // Compute group boundaries while the writer still owns every comment
        // in every gap. This avoids a second formatting pass changing grouping.
        let mut groups = vec![false; items.len()];
        let mut force_blank = vec![false; items.len()];
        for i in 1..items.len() {
            let gap = self.writer.gap(items[i - 1].end(), items[i].start());
            force_blank[i] = Self::attribute_has_map_value(items[i - 1])
                || Self::attribute_has_map_value(items[i]);
            groups[i] = style != BlankLines::Map && (force_blank[i] || gap.has_blank_line());
        }
        let mut widths = vec![0; items.len()];
        if self.config.align_attributes {
            let mut start = 0;
            while start < items.len() {
                let end = (start + 1..items.len())
                    .find(|i| groups[*i])
                    .unwrap_or(items.len());
                let width = items[start..end]
                    .iter()
                    .filter_map(|item| Self::alignment_key(item))
                    .map(str::len)
                    .max()
                    .unwrap_or(0);
                widths[start..end].fill(width);
                start = end;
            }
        }

        self.writer.indent_more();
        let mut from = open.span.end;
        let mut comma_end = None;
        for (i, item) in items.iter().enumerate() {
            self.writer.block_gap(BlockGap {
                from,
                to: item.start(),
                style,
                first: i == 0,
                tail: false,
                force_blank: force_blank[i],
                comma_end,
            });
            self.writer.indent();
            match item {
                CstChild::Node(node) if Self::is_entry(node) => {
                    let unaligned = matches!(node.kind, NodeKind::LetBinding | NodeKind::LocalBinding)
                        || (node.kind == NodeKind::ArgumentsParam && node.children.iter().any(|child| {
                            matches!(child, CstChild::Node(n) if n.kind == NodeKind::ArgumentsParamBlock)
                        }));
                    self.format_entry(node, if unaligned { 0 } else { widths[i] });
                }
                _ => self.format_child(item),
            }
            from = item.end();
            comma_end = match item {
                CstChild::Node(node) if node.kind == NodeKind::MapEntry => {
                    node.children.iter().find_map(|child| {
                        if let CstChild::Token(token) = child
                            && token.text == ","
                        {
                            Some(token.span.end)
                        } else {
                            None
                        }
                    })
                }
                _ => None,
            };
        }
        self.writer.block_gap(BlockGap {
            from,
            to: close.span.start,
            style,
            first: items.is_empty(),
            tail: true,
            force_blank: false,
            comma_end,
        });
        self.writer.indent_less();
        self.writer.indent();
        self.token(close);
    }

    fn alignment_key(child: &CstChild) -> Option<&str> {
        let CstChild::Node(node) = child else {
            return None;
        };
        let node = Self::entry_node(node);
        let aligns = matches!(
            node.kind,
            NodeKind::Attribute
                | NodeKind::ValidationBlockAttr
                | NodeKind::MapEntry
                | NodeKind::ArgumentsParam
                | NodeKind::ArgumentsParamAttr
                | NodeKind::AttributesParam
                | NodeKind::ExportsParam
                | NodeKind::WaitUntilAttr
                | NodeKind::WaitTimeoutAttr
                | NodeKind::WaitDependsOnAttr
        );
        if !aligns || (node.kind == NodeKind::ArgumentsParam && node.children.iter().any(|child| {
            matches!(child, CstChild::Node(node) if node.kind == NodeKind::ArgumentsParamBlock)
        })) { return None; }
        let token = node.children.first()?.first_token()?;
        // Keep the existing key selection: quoted map keys contribute to
        // alignment widths, while quoted resource attribute keys do not.
        if node.kind == NodeKind::Attribute && !Self::is_identifier(&token.text) {
            return None;
        }
        Some(&token.text)
    }

    fn attribute_has_map_value(child: &CstChild) -> bool {
        let CstChild::Node(node) = child else {
            return false;
        };
        if node.kind != NodeKind::Attribute {
            return false;
        }
        let mut after_equals = false;
        for child in &node.children {
            match child {
                CstChild::Token(token) if token.text == "=" => after_equals = true,
                CstChild::Node(value) if after_equals => {
                    let value = Self::unwrap_value(value);
                    return value.kind == NodeKind::Map && value.children.iter().any(|child| {
                        matches!(child, CstChild::Node(node) if matches!(node.kind, NodeKind::MapEntry | NodeKind::NestedBlock))
                    });
                }
                _ => {}
            }
        }
        false
    }

    fn unwrap_value(node: &CstNode) -> &CstNode {
        if matches!(
            node.kind,
            NodeKind::PipeExpr | NodeKind::ComposeExpr | NodeKind::Primary | NodeKind::PostfixExpr
        ) && !node.children.iter().any(|child| {
            matches!(child,
                CstChild::Node(n) if matches!(n.kind, NodeKind::FieldAccess | NodeKind::IndexAccess)
            )
        }) && let Some(inner) = node.children.iter().find_map(|child| match child {
            CstChild::Node(n) => Some(n),
            _ => None,
        }) {
            return Self::unwrap_value(inner);
        }
        node
    }
}
