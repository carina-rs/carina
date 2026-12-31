//! Lists and inline types share token emission and entry formatting.

use super::super::cst::{CstChild, CstNode, NodeKind};
use super::super::format::Formatter;
use super::super::parser::Rule;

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
        let is_struct = node.children.iter().any(|child| {
            matches!(child,
                CstChild::Token(token) if token.rule == Rule::kw_struct
            )
        });
        let has_fields = node.children.iter().any(|child| {
            matches!(child,
                CstChild::Node(fields) if fields.children.iter().any(|child| matches!(child,
                    CstChild::Node(field) if field.kind == NodeKind::StructField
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
                _ => self.format_child(child),
            }
        }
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
        let preserve_trailing_comma = !multiline
            && items.len() == 1
            && items[0].comma_end.is_some()
            && self.after_let_start == Some(open.span.start);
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
                    multiline,
                );
                if preserve_trailing_comma {
                    self.writer.comma();
                }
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
    use pest::iterators::Pair;

    use crate::formatter::{FormatConfig, format};
    use crate::parser::{Rule, parse_rule_for_test};

    fn canonical_tree(source: &str) -> Vec<(usize, Rule, String)> {
        fn collect(pair: Pair<'_, Rule>, depth: usize, tree: &mut Vec<(usize, Rule, String)>) {
            let rule = pair.as_rule();
            if rule == Rule::string {
                tree.push((
                    depth,
                    rule,
                    crate::parser::decode_attribute_key(pair.as_str()).unwrap(),
                ));
                return;
            }
            let mut children = pair.clone().into_inner().peekable();
            // Composite spans contain trivia and optional commas. Keep their
            // rules, depth, and terminal text instead; plain strings are atoms above.
            let text = if children.peek().is_none() && !matches!(rule, Rule::list | Rule::map) {
                pair.as_str().trim().to_owned()
            } else {
                String::new()
            };
            tree.push((depth, rule, text));
            for child in children {
                collect(child, depth + 1, tree);
            }
        }

        let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
        let pairs = parse_rule_for_test(Rule::file, preprocessed.transformed_source())
            .unwrap_or_else(|error| panic!("canonical parser: {error}\n{source}"));
        let mut tree = Vec::new();
        for pair in pairs {
            collect(pair, 0, &mut tree);
        }
        tree
    }

    fn assert_format(source: &str, expected: &str) {
        let before = canonical_tree(source);
        let config = FormatConfig::default();
        let actual = format(source, &config).unwrap();
        assert_eq!(actual, expected, "source:\n{source}");
        assert_eq!(canonical_tree(&actual), before, "source:\n{source}");
        assert_eq!(
            format(&actual, &config).unwrap(),
            actual,
            "source:\n{source}"
        );
    }

    #[test]
    fn canonical_tree_distinguishes_a_list_after_xs_from_indexing_xs() {
        let list = canonical_tree("fn f(xs) { let b = xs\n[1,] |> f() }");
        let index = canonical_tree("fn f(xs) { let b = xs[1]\nf() }");
        let terminals = |tree: &[(usize, Rule, String)]| {
            tree.iter()
                .map(|(_, _, text)| text)
                .filter(|text| !text.is_empty())
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(terminals(&list), terminals(&index));
        assert!(list.iter().any(|(_, rule, _)| *rule == Rule::list));
        assert!(index.iter().any(|(_, rule, _)| *rule == Rule::index_access));
        assert_ne!(list, index);
        assert_ne!(
            canonical_tree("let xs = [[1], 2]\n"),
            canonical_tree("let xs = [[1, 2]]\n")
        );
    }

    #[test]
    fn body_result_lists_preserve_disambiguating_commas() {
        let cases = [
            ("  let b=xs\n  [1,]", "  let b = xs\n  [1,]"),
            ("  let b=x as T\n  [1,]", "  let b = x as T\n  [1,]"),
            ("  let b=xs\n  ['a',]", "  let b = xs\n  ['a',]"),
            ("  let b=xs\n  [\"a\",]", "  let b = xs\n  ['a',]"),
            ("  let b=xs\n  [b,]", "  let b = xs\n  [b,]"),
            ("  let b=xs\n  [[1,],]", "  let b = xs\n  [[1],]"),
            ("  let b=xs\n  [1,]??xs", "  let b = xs\n  [1,] ?? xs"),
            ("  let b=xs\n  [1,][0]", "  let b = xs\n  [1,][0]"),
            ("  let b=xs\n  [1,]|>f()", "  let b = xs\n  [1,] |> f()"),
            ("  let b=xs\n  [1 /* c */,]", "  let b = xs\n  [1 /* c */,]"),
            ("  let b=xs\n  [/* c */ 1,]", "  let b = xs\n  [/* c */ 1,]"),
            ("  let b=xs\n  [1, /* c */]", "  let b = xs\n  [1 /* c */,]"),
            (
                "  let b=xs\n  # between\n  [1,]",
                "  let b = xs\n  # between\n  [1,]",
            ),
            ("  let b=xs\n\n  [1,]", "  let b = xs\n\n  [1,]"),
            (
                "  let a=xs\n  let b=a\n  [1,]",
                "  let a = xs\n  let b = a\n  [1,]",
            ),
            ("  let b=f(xs)\n  [1,]", "  let b = f(xs)\n  [1,]"),
            ("  let b=[2,]\n  [1,]", "  let b = [2]\n  [1,]"),
            (
                "  let b={x=xs}\n  [1,]",
                "  let b = {\n    x = xs\n  }\n  [1,]",
            ),
            ("  let b=\"x\"\n  [1,]", "  let b = 'x'\n  [1,]"),
            (
                "  let b=if true { xs } else { xs }\n  [1,]",
                "  let b = if true {\n    xs\n  } else {\n    xs\n  }\n  [1,]",
            ),
            (
                "  let b=<<EOF\nfirst\nsecond\nEOF\n  [1,]",
                "  let b = <<EOF\nfirst\nsecond\nEOF\n  [1,]",
            ),
            (
                "  let b=if true { let c=xs [2,] } else { [3,] }\n  [1,]",
                "  let b = if true {\n    let c = xs\n    [2,]\n  } else {\n    [3]\n  }\n  [1,]",
            ),
        ];
        for head in [
            "fn f(xs) {",
            "let value = if true {",
            "let value = if false {\n  []\n} else {",
        ] {
            for (body, expected) in cases {
                assert_format(
                    &format!("{head}\n{body}\n}}\n"),
                    &format!("{head}\n{expected}\n}}\n"),
                );
            }
        }
    }

    #[test]
    fn other_body_lists_keep_current_comma_formatting() {
        let cases = [
            ("  let b=xs\n  [1,2,]", "  let b = xs\n  [1, 2]"),
            ("  [1,]", "  [1]"),
            ("  let x=[1,]\n  x", "  let x = [1]\n  x"),
            ("  let b=xs\n  f([1,])", "  let b = xs\n  f([1])"),
            (
                "  let b={value=[1,]}\n  b",
                "  let b = {\n    value = [1]\n  }\n  b",
            ),
            (
                "  let b=xs\n  mock.test.resource {value=[1,]}",
                "  let b = xs\n  mock.test.resource {\n    value = [1]\n  }",
            ),
            ("  let b=xs\n  [\n1,\n]", "  let b = xs\n  [\n    1,\n  ]"),
            ("  let b=xs\n  []", "  let b = xs\n  []"),
            ("  let b=x as T\n  [1]", "  let b = x as T\n  [1]"),
        ];
        for head in [
            "fn f(xs) {",
            "let value = if true {",
            "let value = if false {\n  []\n} else {",
        ] {
            for (body, expected) in cases {
                assert_format(
                    &format!("{head}\n{body}\n}}\n"),
                    &format!("{head}\n{expected}\n}}\n"),
                );
            }
        }
        assert_format("let x=[1,]\n", "let x = [1]\n");
    }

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
