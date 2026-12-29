//! Lists and inline types share token emission and entry formatting.

use super::super::cst::{CstChild, CstNode, Token};
use super::super::format::Formatter;
use super::super::writer::ListPart;

struct ListItem<'a> {
    child: &'a CstChild,
    comma: Option<&'a Token>,
}

fn list_items<'a>(children: impl IntoIterator<Item = &'a CstChild>) -> Vec<ListItem<'a>> {
    let mut items: Vec<ListItem<'a>> = Vec::new();
    for child in children {
        if let CstChild::Token(token) = child
            && token.text == ","
        {
            items.last_mut().expect("comma follows an element").comma = Some(token);
        } else {
            items.push(ListItem { child, comma: None });
        }
    }
    items
}

impl Formatter {
    pub(in crate::formatter) fn format_type_expr(&mut self, node: &CstNode) {
        // Keep the existing keyword-as-name behavior (#4915). A field whose
        // name is `struct` is not recognized by the existing field heuristic.
        if Self::struct_field(node) {
            self.format_entry(node, 0);
            return;
        }
        let is_struct = node.children.iter().any(|child| {
            matches!(child,
                CstChild::Token(token) if token.text == "struct"
            )
        });
        let has_fields = node.children.iter().any(|child| {
            matches!(child,
                CstChild::Node(fields) if fields.children.iter().any(|child| matches!(child,
                    CstChild::Node(field) if Self::struct_field(field)
                ))
            )
        });
        for (i, child) in node.children.iter().enumerate() {
            match child {
                CstChild::Token(token) if token.text == "|" => {
                    self.writer.binary_operator(token);
                }
                CstChild::Token(token) if token.text == "{" && is_struct => {
                    self.writer.space();
                    self.token(token);
                    if has_fields {
                        self.writer.space();
                    }
                }
                CstChild::Token(token) if token.text == "}" && is_struct => {
                    if has_fields {
                        self.writer.space();
                    }
                    self.token(token);
                }
                CstChild::Token(token)
                    if token.text == ","
                        && node.children[i + 1..]
                            .iter()
                            .any(|child| matches!(child, CstChild::Node(_))) =>
                {
                    self.token(token);
                    self.writer.space();
                }
                // Omit the optional trailing struct-field comma.
                CstChild::Token(token) if token.text == "," => {}
                CstChild::Node(field)
                    if matches!(field.children.first(), Some(CstChild::Token(token)) if token.text == "struct")
                        && matches!(field.children.get(1), Some(CstChild::Token(token)) if token.text == ":") =>
                    {}
                _ => self.format_child(child),
            }
        }
    }

    fn struct_field(node: &CstNode) -> bool {
        matches!(node.children.first(), Some(CstChild::Token(token)) if token.text != "struct")
            && matches!(node.children.get(1), Some(CstChild::Token(token)) if token.text == ":")
    }

    pub(in crate::formatter) fn format_list(&mut self, node: &CstNode) {
        let Some(CstChild::Token(open)) = node.children.first() else {
            unreachable!("list open")
        };
        let Some(CstChild::Token(close)) = node.children.last() else {
            unreachable!("list close")
        };
        let children = &node.children[1..node.children.len() - 1];
        let items = list_items(children);
        // Only direct gaps determine list layout. A line comment or a newline
        // inside a nested expression must not promote the enclosing list.
        let mut from = open.span.end;
        let mut multiline = false;
        for child in children
            .iter()
            .chain(std::iter::once(node.children.last().unwrap()))
        {
            let gap = self.writer.gap(from, child.start());
            multiline |= gap.has_newline || gap.comments.iter().any(|c| c.line);
            from = child.end();
        }
        let sorted = self.block_stack.last().map(String::as_str) == Some("directives")
            && self.attr_stack.last().map(String::as_str) == Some("depends_on");
        self.token(open);
        if multiline {
            self.writer.newline();
            self.writer.indent_more();
        }
        if items.is_empty() {
            if multiline {
                self.writer
                    .list_comments_before(close.span.start, true, true);
            } else {
                self.writer.empty_list_comments_before(close.span.start);
            }
        } else {
            self.writer.begin_sequence(multiline);
            self.writer
                .list_comments_before(items[0].child.start(), multiline, true);
            self.writer.end_piece(0, String::new(), ListPart::Leading);
            for (i, item) in items.iter().enumerate() {
                if multiline {
                    self.writer.indent();
                }
                self.format_child(item.child);
                let key = if sorted {
                    item.child
                        .first_token()
                        .map(|token| token.text.clone())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                self.writer.end_piece(i, key, ListPart::Element);

                let next = items.get(i + 1);
                let to = next.map_or(close.span.start, |item| item.child.start());
                let gap = self.writer.gap(item.child.end(), to);
                let comma_line_end = item.comma.and_then(|comma| {
                    self.writer
                        .gap(comma.span.end, to)
                        .comments
                        .into_iter()
                        .take_while(|comment| comment.same_line)
                        .last()
                        .map(|comment| comment.end)
                });
                let mut run_len = 0;
                let mut run_ends_line = false;
                for comment in &gap.comments {
                    let on_comma_line = item
                        .comma
                        .is_some_and(|comma| comment.start >= comma.span.end)
                        && comma_line_end.is_some_and(|end| comment.end <= end);
                    if !comment.same_line && !on_comma_line {
                        break;
                    }
                    run_len += 1;
                    if comment.line {
                        run_ends_line = true;
                        break;
                    }
                }
                // Attach the complete initial run together. Moving an earlier
                // block comment past a trailing line comment changes order.
                for (index, comment) in gap.comments.iter().enumerate() {
                    let trailing = index < run_len && (run_ends_line || next.is_none());
                    let part = if trailing {
                        ListPart::Trailing
                    } else if next.is_some() {
                        ListPart::Leading
                    } else {
                        ListPart::Tail
                    };
                    self.writer
                        .list_comments_before(comment.end, multiline, !trailing);
                    self.writer
                        .end_piece(if trailing { i } else { i + 1 }, String::new(), part);
                }
                if multiline || next.is_some() {
                    if let Some(comma) = item.comma {
                        // Gap comments have already been written in source
                        // order. Reassembly attaches them around this real
                        // comma without giving a rule ownership of their text.
                        self.token(comma);
                    } else {
                        debug_assert!(next.is_none(), "only the final comma may be absent");
                        self.writer.comma();
                    }
                    self.writer.end_piece(i, String::new(), ListPart::Comma);
                }
            }
            self.writer.finish_sequence();
        }
        if multiline {
            self.writer.newline();
            self.writer.indent_less();
            self.writer.indent();
        }
        self.token(close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formatter::cst::Span;
    use std::cell::Cell;

    #[test]
    fn pairing_list_elements_and_commas_visits_each_child_once() {
        let mut children = Vec::new();
        for index in 0..10_000 {
            children.push(CstChild::Token(Token::new(
                index.to_string(),
                Span::new(index * 2, index * 2 + 1),
            )));
            children.push(CstChild::Token(Token::new(
                ",".into(),
                Span::new(index * 2 + 1, index * 2 + 2),
            )));
        }
        let visits = Cell::new(0);
        let items = list_items(children.iter().inspect(|_| visits.set(visits.get() + 1)));
        assert_eq!(visits.get(), children.len());
        assert_eq!(items.len(), 10_000);
        assert!(items.iter().all(|item| item.comma.is_some()));
    }
}
