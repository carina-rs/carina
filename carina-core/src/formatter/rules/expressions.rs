//! Inline expressions use real tokens, letting the writer emit every comment.

use super::super::cst::{CstChild, CstNode};
use super::super::format::Formatter;
use super::super::parser::Rule;

impl Formatter {
    pub(in crate::formatter) fn format_operators(&mut self, node: &CstNode) {
        for child in &node.children {
            match child {
                CstChild::Token(token)
                    if matches!(
                        token.text.as_str(),
                        "|>" | "??"
                            | ">>"
                            | "+"
                            | "-"
                            | "*"
                            | "/"
                            | "%"
                            | "&&"
                            | "||"
                            | "=="
                            | "!="
                            | ">="
                            | "<="
                            | ">"
                            | "<"
                    ) || token.rule == Some(Rule::as_keyword) =>
                {
                    self.writer.binary_operator(token);
                }
                CstChild::Token(token) if token.text == "," => {
                    self.token(token);
                    self.writer.space();
                }
                _ => self.format_child(child),
            }
        }
    }

    pub(in crate::formatter) fn format_require(&mut self, node: &CstNode) {
        for child in &node.children {
            self.format_child(child);
            if matches!(child, CstChild::Token(token) if matches!(token.text.as_str(), "require" | ","))
            {
                self.writer.space();
            }
        }
    }
}
