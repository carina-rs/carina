//! Shared formatting for attributes and map entries.

use super::super::cst::{CstChild, CstNode, NodeKind, Trivia};
use super::super::format::Formatter;

pub(super) struct KeyValueParts<'a> {
    pub(super) key: &'a str,
    before_equals: Vec<&'a Trivia>,
    after_equals: Vec<&'a Trivia>,
    value: &'a CstChild,
    pub(super) after_value: &'a [CstChild],
}

impl<'a> KeyValueParts<'a> {
    pub(super) fn new(node: &'a CstNode) -> Self {
        debug_assert!(matches!(
            node.kind,
            NodeKind::Attribute | NodeKind::MapEntry
        ));
        let mut children = node.children.iter();
        let Some(CstChild::Token(key)) = children.next() else {
            unreachable!("key-value entry has a key token");
        };
        let mut before_equals = Vec::new();
        for child in children.by_ref() {
            match child {
                CstChild::Trivia(trivia) => before_equals.push(trivia),
                CstChild::Token(token) if token.text == "=" => break,
                _ => unreachable!("key is followed by trivia and equals"),
            }
        }
        let mut after_equals = Vec::new();
        let value = loop {
            match children.next().expect("key-value entry has a value") {
                CstChild::Trivia(trivia) => after_equals.push(trivia),
                child => break child,
            }
        };
        Self {
            key: &key.text,
            before_equals,
            after_equals,
            value,
            after_value: children.as_slice(),
        }
    }
}

impl Formatter {
    pub(super) fn format_key_value(&mut self, parts: KeyValueParts<'_>, align_to: usize) {
        let KeyValueParts {
            key,
            before_equals,
            after_equals,
            value,
            after_value,
        } = parts;
        // Map tails, including commas, are handled by collect_map_items.
        debug_assert!(after_value.iter().all(|child| match child {
            CstChild::Trivia(_) => true,
            CstChild::Token(token) => token.text == ",",
            CstChild::Node(_) => false,
        }));

        let entry_indent = self.current_indent;
        self.write_indent();
        self.write_token(key);
        let has_key_comment = before_equals
            .iter()
            .any(|trivia| matches!(trivia, Trivia::LineComment(_) | Trivia::BlockComment(_)));
        if !has_key_comment && key.len() < align_to {
            self.write(&" ".repeat(align_to - key.len()));
        }
        if self.format_key_value_comments(&before_equals, entry_indent) {
            self.write(" ");
        }
        self.write("=");
        if self.format_key_value_comments(&after_equals, entry_indent) {
            self.write(" ");
        }
        match value {
            CstChild::Node(node) => self.format_node(node),
            CstChild::Token(token) => self.write_token(&token.text),
            CstChild::Trivia(_) => unreachable!("value is an expression"),
        }
        self.current_indent = entry_indent;
    }

    // Return whether the next token needs a separating space.
    fn format_key_value_comments(&mut self, trivia: &[&Trivia], entry_indent: usize) -> bool {
        let mut needs_space = true;
        for comment in trivia {
            match comment {
                Trivia::LineComment(_) | Trivia::BlockComment(_) => {
                    if needs_space {
                        self.write(" ");
                    }
                    self.write_trivia(comment);
                    if matches!(comment, Trivia::LineComment(_)) {
                        self.write_newline();
                        self.current_indent = entry_indent + 1;
                        self.write_indent();
                        needs_space = false;
                    } else {
                        needs_space = true;
                    }
                }
                Trivia::Whitespace(_) | Trivia::Newline => {}
            }
        }
        needs_space
    }
}
