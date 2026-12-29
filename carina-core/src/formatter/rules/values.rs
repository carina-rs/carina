//! Lists and inline types share token emission and entry formatting.

use super::super::cst::{CstChild, CstNode};
use super::super::format::Formatter;

struct ListItem<'a> {
    child: &'a CstChild,
    comma_end: Option<usize>,
}

fn is_comma(child: &CstChild) -> bool {
    matches!(child, CstChild::Token(token) if token.text == ",")
}

fn list_items(children: &[CstChild]) -> impl Iterator<Item = ListItem<'_>> {
    children.split_inclusive(is_comma).filter_map(|segment| {
        let child = segment.first().filter(|child| !is_comma(child))?;
        let comma_end = segment
            .last()
            .filter(|child| is_comma(child))
            .map(CstChild::end);
        Some(ListItem { child, comma_end })
    })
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
        let items: Vec<_> = list_items(children).collect();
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
            self.writer
                .empty_list_comments_before(close.span.start, multiline);
        } else {
            self.writer.begin_items();
            for (index, item) in items.iter().enumerate() {
                self.writer
                    .list_leading_before(item.child.start(), multiline);
                if multiline {
                    self.writer.indent();
                }
                self.format_child(item.child);
                if multiline {
                    self.writer.comma();
                }
                let next = items.get(index + 1);
                let to = next.map_or(close.span.start, |item| item.child.start());
                self.writer.list_trailing_comments(
                    item.child.end(),
                    to,
                    item.comma_end,
                    next.is_some(),
                );
                if multiline {
                    self.writer.newline();
                }
                let sort_key = sorted.then(|| {
                    item.child
                        .first_token()
                        .map(|token| token.text.clone())
                        .unwrap_or_default()
                });
                self.writer.end_item(sort_key);
            }
            self.writer.finish_items(if multiline { "" } else { ", " });
            self.writer.list_leading_before(close.span.start, multiline);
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
    use crate::formatter::{FormatConfig, format};

    #[test]
    fn many_list_items_use_only_synthesized_commas() {
        let elements: Vec<_> = (0..2_048).map(|index| index.to_string()).collect();
        let source = format!("let xs=[{},]", elements.join(" ,"));
        let expected = format!("let xs = [{}]\n", elements.join(", "));
        let actual = format(&source, &FormatConfig::default()).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(format(&actual, &FormatConfig::default()).unwrap(), actual);
    }
}
