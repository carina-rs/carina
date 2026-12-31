//! The only owner and emitter of comments and formatted text.

use std::collections::VecDeque;

use pest::iterators::{Pair, Pairs};
use unicode_width::UnicodeWidthStr;

use super::config::FormatConfig;
use super::cst::{Span, Token};
use super::parser::Rule;
use crate::heredoc::{PreprocessResult, heredoc_starts_at};
use crate::parser::{encode_string_literal, unescape_string};

// Neither comments nor their text can be taken out of the writer. Each removal
// from this queue is paired with an append to output in this module.
#[derive(Debug)]
struct Comment {
    span: Span,
    text: String,
    kind: CommentKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentKind {
    Line,
    Block,
}

#[derive(Debug, Clone)]
pub(super) struct CommentFacts {
    pub start: usize,
    pub end: usize,
    pub line: bool,
    pub same_line: bool,
    pub same_line_as_to: bool,
    pub blank_before: bool,
}

#[derive(Debug, Default, Clone)]
pub(super) struct Gap {
    pub comments: Vec<CommentFacts>,
    pub blank_before_to: bool,
    pub has_newline: bool,
}

impl Gap {
    pub fn has_blank_line(&self) -> bool {
        self.blank_before_to || self.comments.iter().any(|c| c.blank_before)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BlankLines {
    Map,
    AsWritten,
}

pub(super) struct BlockGap {
    pub from: usize,
    pub to: usize,
    pub style: BlankLines,
    pub first: bool,
    pub tail: bool,
    pub force_blank: bool,
    pub comma_end: Option<usize>,
}

// Preserve lexical and whitespace state together with each fragment's bytes.
struct Written {
    text: String,
    content_end: usize,
    line_end: LineEnd,
    line_comments: Vec<usize>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LineEnd {
    #[default]
    Open,
    LineComment,
    Heredoc,
}

struct Items {
    prefix: Written,
    written: Vec<(Option<String>, Written)>,
    separator: String,
    sorted: bool,
}

pub(super) struct Writer<'a> {
    output: String,
    // Whitespace belonging to comments and heredocs is content, not layout.
    content_end: usize,
    line_end: LineEnd,
    line_comments: Vec<usize>,
    preprocessed: &'a PreprocessResult,
    comments: VecDeque<Comment>,
    indent: usize,
    indent_unit: String,
    items: Vec<Items>,
}

impl std::fmt::Debug for Writer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("unwritten_comments", &self.comments.len())
            .finish_non_exhaustive()
    }
}

impl<'a> Writer<'a> {
    pub fn new(
        preprocessed: &'a PreprocessResult,
        pairs: Pairs<'_, Rule>,
        config: &FormatConfig,
    ) -> Self {
        let mut spans = Vec::new();
        for pair in pairs {
            collect_comment_spans(pair, &mut spans);
        }
        Self::from_comment_spans(preprocessed, spans, config)
    }

    fn from_comment_spans(
        preprocessed: &'a PreprocessResult,
        spans: impl IntoIterator<Item = Span>,
        config: &FormatConfig,
    ) -> Self {
        Self {
            output: String::new(),
            content_end: 0,
            line_end: LineEnd::Open,
            line_comments: Vec::new(),
            preprocessed,
            comments: spans
                .into_iter()
                .map(|span| {
                    let text = preprocessed.original_slice(span.start..span.end).to_owned();
                    let kind = if text.starts_with("/*") {
                        CommentKind::Block
                    } else {
                        CommentKind::Line
                    };
                    Comment { span, text, kind }
                })
                .collect(),
            indent: 0,
            indent_unit: config.indent_string(),
            items: Vec::new(),
        }
    }

    pub fn indent_more(&mut self) {
        self.indent += 1;
    }

    pub fn indent_less(&mut self) {
        self.indent -= 1;
    }

    /// All geometry is computed outside comment bodies. In particular a newline
    /// inside a block comment is not a pest `newline` trivia token.
    pub fn gap(&self, from: usize, to: usize) -> Gap {
        let source = self.preprocessed.transformed_source();
        let mut gap = Gap::default();
        let mut cursor = from;
        let mut crossed_newline = false;
        let mut after_line_comment = false;
        let start = self.comments.partition_point(|c| c.span.start < from);
        let end = self.comments.partition_point(|c| c.span.start < to);
        for comment in self.comments.range(start..end) {
            let newlines = newline_count(&source[cursor..comment.span.start]);
            crossed_newline |= newlines > 0;
            gap.comments.push(CommentFacts {
                start: comment.span.start,
                end: comment.span.end,
                line: comment.kind == CommentKind::Line,
                same_line: !crossed_newline && !after_line_comment,
                same_line_as_to: false,
                blank_before: newlines > 1,
            });
            after_line_comment |= comment.kind == CommentKind::Line;
            cursor = comment.span.end;
        }
        let newlines = newline_count(&source[cursor..to]);
        gap.blank_before_to = newlines > 1;
        gap.has_newline = crossed_newline || newlines > 0;
        let mut newline_after = newlines > 0;
        for i in (0..gap.comments.len()).rev() {
            gap.comments[i].same_line_as_to = !newline_after;
            if i > 0 {
                newline_after |=
                    newline_count(&source[gap.comments[i - 1].end..gap.comments[i].start]) > 0;
            }
        }
        gap
    }

    pub fn token(&mut self, token: &Token) {
        self.inline_before(token.span.start);
        let span = token.span.start..token.span.end;
        // A string can contain a collapsed heredoc without being one itself.
        // Only the authored slice can restore that case.
        let text = self.preprocessed.original_slice(span.clone());
        let heredoc = self.preprocessed.is_heredoc(span);
        let keep_heredoc = heredoc
            && self.current_line_prefix().is_some_and(|prefix| {
                let (opener, _) = text.split_once('\n').expect("heredoc opener line");
                heredoc_starts_at(&format!("{prefix}{opener}"), prefix.len())
            });
        if keep_heredoc {
            self.append(text, LineEnd::Heredoc);
        } else {
            let text = if heredoc { &token.text } else { text };
            self.append(&normalize_string_quotes(text), LineEnd::Open);
        }
        self.content_end = self.output.len();
    }

    /// Reconstruct the current line across buffered list fragments in source
    /// order. A sorted inline list's final prefix is not settled yet; multi-line
    /// lists are settled because every item starts a line.
    fn current_line_prefix(&self) -> Option<String> {
        if self.line_end != LineEnd::Open {
            return Some(String::new());
        }
        if let Some((_, tail)) = self.output.rsplit_once('\n') {
            return Some(tail.to_owned());
        }
        let mut tails = vec![self.output.as_str()];
        'line: for items in self.items.iter().rev() {
            if items.sorted && !items.separator.is_empty() {
                return None;
            }
            let pieces = items
                .written
                .iter()
                .rev()
                .flat_map(|(_, written)| {
                    [
                        (items.separator.as_str(), LineEnd::Open),
                        (written.text.as_str(), written.line_end),
                    ]
                })
                .chain(std::iter::once((
                    items.prefix.text.as_str(),
                    items.prefix.line_end,
                )));
            for (piece, line_end) in pieces {
                if line_end != LineEnd::Open {
                    break 'line;
                }
                if let Some((_, tail)) = piece.rsplit_once('\n') {
                    tails.push(tail);
                    break 'line;
                }
                tails.push(piece);
            }
        }
        tails.reverse();
        Some(tails.concat())
    }

    /// Emit comments before an operator before deciding whether the operator is
    /// at the start of a continuation line, matching expression formatting.
    pub fn binary_operator(&mut self, token: &Token) {
        self.inline_before(token.span.start);
        if self.line_has_content() {
            self.trim_inline_space();
            self.append(" ", LineEnd::Open);
        }
        self.token(token);
        self.append(" ", LineEnd::Open);
    }

    pub fn space(&mut self) {
        if self.line_has_content() && !self.output.ends_with([' ', '\t']) {
            self.append(" ", LineEnd::Open);
        }
    }

    pub fn padding(&mut self, count: usize) {
        self.append(&" ".repeat(count), LineEnd::Open);
    }

    pub fn indent(&mut self) {
        if !self.line_has_content() {
            self.trim_inline_space();
            self.append(&self.indent_unit.repeat(self.indent), LineEnd::Open);
        }
    }

    pub fn newline(&mut self) {
        self.trim_inline_space();
        if !self.output.ends_with('\n') {
            self.output.push('\n');
        }
        if self.line_end != LineEnd::Heredoc {
            self.line_end = LineEnd::Open;
        }
    }

    pub fn blank_line(&mut self) {
        self.separate(1);
    }

    fn separate(&mut self, blank_lines: usize) {
        self.newline();
        let have = self
            .output
            .bytes()
            .rev()
            .take_while(|c| *c == b'\n')
            .count();
        for _ in have..=blank_lines {
            self.append("\n", LineEnd::Open);
        }
    }

    /// Line comments and heredoc markers own the rest of their line, including
    /// when fragments are moved or joined after list sorting.
    fn append(&mut self, text: &str, line_end: LineEnd) {
        if text.is_empty() {
            return;
        }
        if self.line_end == LineEnd::Heredoc && text.bytes().all(|c| matches!(c, b' ' | b'\t')) {
            return;
        }
        if self.line_end != LineEnd::Open && !text.starts_with(['\n', '\r']) {
            let continuation = usize::from(self.line_end == LineEnd::LineComment);
            self.newline();
            self.output
                .push_str(&self.indent_unit.repeat(self.indent + continuation));
        }
        self.output.push_str(text);
        self.line_end = line_end;
    }

    fn take_output(&mut self) -> Written {
        Written {
            text: std::mem::take(&mut self.output),
            content_end: std::mem::take(&mut self.content_end),
            line_end: std::mem::take(&mut self.line_end),
            line_comments: std::mem::take(&mut self.line_comments),
        }
    }

    fn append_written(&mut self, written: Written) {
        let Written {
            text,
            content_end,
            line_end,
            line_comments,
        } = written;
        self.append(&text, line_end);
        let start = self.output.len() - text.len();
        self.line_comments
            .extend(line_comments.into_iter().map(|offset| start + offset));
        if content_end > 0 {
            self.content_end = start + content_end;
        }
    }

    fn line_has_content(&self) -> bool {
        if self.line_end == LineEnd::Heredoc {
            return false;
        }
        let start = self.output.rfind('\n').map_or(0, |i| i + 1);
        self.output[start..]
            .chars()
            .any(|c| !matches!(c, ' ' | '\t'))
    }

    fn trim_inline_space(&mut self) {
        while self.output.len() > self.content_end && self.output.ends_with([' ', '\t']) {
            self.output.pop();
        }
    }

    fn has_comment_before(&self, to: usize) -> bool {
        self.comments.front().is_some_and(|c| c.span.start < to)
    }

    fn append_comment(&mut self, block_spaces: Option<usize>) -> bool {
        let comment = self.comments.pop_front().expect("unwritten comment");
        match comment.kind {
            CommentKind::Line => {
                if self.line_has_content() {
                    self.trim_inline_space();
                }
            }
            CommentKind::Block => {
                if let Some(spaces) = block_spaces
                    && self.line_has_content()
                {
                    self.trim_inline_space();
                    self.append(&" ".repeat(spaces), LineEnd::Open);
                }
            }
        }
        let line = comment.kind == CommentKind::Line;
        self.append(
            &comment.text,
            if line {
                LineEnd::LineComment
            } else {
                LineEnd::Open
            },
        );
        if line {
            self.line_comments
                .push(self.output.len() - comment.text.len());
        }
        self.content_end = self.output.len();
        line
    }

    fn append_inline_comment(&mut self, block_spaces: usize, continuation: bool) {
        let line = self.append_comment(Some(block_spaces));
        if continuation {
            if line {
                self.newline();
                self.append(&self.indent_unit.repeat(self.indent + 1), LineEnd::Open);
            } else {
                self.space();
            }
        }
    }

    fn append_own_comment(&mut self) {
        if !self.output.is_empty() {
            self.newline();
        }
        self.indent();
        self.append_comment(None);
        self.newline();
    }

    pub fn inline_before(&mut self, to: usize) {
        let after_heredoc = self.line_end == LineEnd::Heredoc;
        while self.has_comment_before(to) {
            if after_heredoc {
                self.append_own_comment();
                self.indent();
            } else {
                self.append_inline_comment(1, true);
            }
        }
    }

    /// Write a gap once, before the next item. This includes trailing comments
    /// on the previous item, so no item formatter owns indentation or newlines.
    pub fn block_gap(&mut self, layout: BlockGap) {
        let BlockGap {
            from,
            to,
            style,
            first,
            tail,
            force_blank,
            comma_end,
        } = layout;
        let gap = self.gap(from, to);
        let is_own = |c: &CommentFacts| {
            if style == BlankLines::Map {
                !trails_previous_item(c, comma_end, !tail)
            } else {
                !c.same_line
            }
        };
        let has_own = gap.comments.iter().any(is_own);
        let blank_above = !first
            && match style {
                BlankLines::Map => gap.has_blank_line() && (!tail || has_own),
                BlankLines::AsWritten => !tail && force_blank && !gap.has_blank_line(),
            };
        let mut wrote_own = false;
        for comment in &gap.comments {
            if is_own(comment) {
                self.newline();
                if (!wrote_own && blank_above)
                    || (style == BlankLines::AsWritten
                        && comment.blank_before
                        && (!first || wrote_own))
                {
                    self.blank_line();
                }
                self.append_own_comment();
                wrote_own = true;
            } else {
                self.append_inline_comment(2, false);
            }
        }
        self.newline();
        if (!wrote_own && blank_above)
            || (style == BlankLines::AsWritten
                && !tail
                && gap.blank_before_to
                && (!first || wrote_own))
        {
            self.blank_line();
        }
    }

    pub fn file_gap(
        &mut self,
        from: usize,
        to: usize,
        previous: bool,
        next: bool,
        blank_lines: usize,
    ) {
        let gap = self.gap(from, to);
        let mut own = false;
        for comment in &gap.comments {
            if previous && comment.same_line {
                self.append_inline_comment(2, false);
            } else {
                if previous && !own {
                    self.separate(if next { blank_lines } else { 0 });
                }
                self.append_own_comment();
                own = true;
            }
        }
        if next {
            if own {
                if gap.blank_before_to {
                    self.blank_line();
                }
            } else if previous {
                self.separate(blank_lines);
            }
        }
    }

    /// Join a block head to `{`, or `}` to `else`. When comments need a new
    /// line, the next boundary starts at the current block indent.
    pub fn block_boundary_gap(&mut self, from: usize, to: usize) {
        let gap = self.gap(from, to);
        if gap.comments.iter().any(|c| c.line || !c.same_line) {
            for comment in &gap.comments {
                if comment.same_line {
                    self.append_inline_comment(2, false);
                } else {
                    self.append_own_comment();
                }
            }
            self.newline();
            self.indent();
        } else {
            self.inline_before(to);
            self.space();
        }
    }

    pub fn list_leading_before(&mut self, to: usize, multiline: bool) {
        while self.has_comment_before(to) {
            if multiline {
                self.append_own_comment();
            } else {
                self.append_comment(None);
                self.append(" ", LineEnd::Open);
            }
        }
    }

    pub fn list_trailing_comments(
        &mut self,
        from: usize,
        to: usize,
        comma_end: Option<usize>,
        has_next: bool,
        multiline: bool,
    ) {
        let gap = self.gap(from, to);
        for _ in gap
            .comments
            .iter()
            .take_while(|comment| trails_previous_item(comment, comma_end, has_next))
        {
            self.append_inline_comment(if multiline { 2 } else { 1 }, false);
        }
    }

    pub fn empty_list_comments_before(&mut self, to: usize, multiline: bool) {
        let mut first = true;
        while self.has_comment_before(to) {
            if multiline {
                self.append_own_comment();
            } else {
                if !first {
                    self.append(" ", LineEnd::Open);
                }
                self.append_comment(None);
            }
            first = false;
        }
    }

    // List commas are layout, so synthesizing one never flushes the queue.
    pub fn comma(&mut self) {
        self.append(",", LineEnd::Open);
    }

    pub fn begin_items(&mut self, separator: &str, sorted: bool) {
        let prefix = self.take_output();
        self.items.push(Items {
            prefix,
            written: Vec::new(),
            separator: separator.to_owned(),
            sorted,
        });
    }

    /// Each boundary encloses leading comments, the element, its optional
    /// layout comma, trailing comments, and its optional final newline.
    pub fn end_item(&mut self, sort_key: &str) {
        let written = self.take_output();
        let items = self.items.last_mut().expect("open items");
        let sort_key = items.sorted.then(|| sort_key.to_owned());
        items.written.push((sort_key, written));
    }

    /// Stable sorting only permutes complete, contiguously written items.
    pub fn finish_items(&mut self) {
        assert!(
            self.output.is_empty(),
            "every item must have an end boundary"
        );
        let mut items = self.items.pop().expect("open items");
        items.written.sort_by(|(a, _), (b, _)| a.cmp(b));
        self.append_written(items.prefix);
        for (index, (_, written)) in items.written.into_iter().enumerate() {
            if index > 0 {
                self.append(&items.separator, LineEnd::Open);
            }
            self.append_written(written);
        }
    }

    pub fn finish(mut self) -> String {
        assert!(
            self.items.is_empty(),
            "every item sequence must be finished"
        );
        self.indent = 0;
        while !self.comments.is_empty() {
            self.append_own_comment();
        }
        self.trim_inline_space();
        while self.output.ends_with('\n') {
            self.output.pop();
        }
        self.append("\n", LineEnd::Open);
        align_line_comments(&self.output, self.line_comments)
    }
}

/// Align trailing comments on consecutive lines two columns past the widest code.
fn align_line_comments(output: &str, line_comments: Vec<usize>) -> String {
    let mut result = String::with_capacity(output.len());
    let mut comments = line_comments.into_iter().peekable();
    let mut group = Vec::new();
    let mut max_width = 0;
    let mut start = 0;
    for line in output.split_inclusive('\n').chain(std::iter::once("")) {
        let end = start + line.len();
        let trailing = comments
            .next_if(|offset| *offset < end)
            .map(|offset| line.split_at(offset - start))
            .filter(|(code, _)| !code.trim_end_matches([' ', '\t']).is_empty());
        if let Some((code, comment)) = trailing {
            // Widths: full-width characters and emoji 2, combining marks 0, tab 1.
            let width = UnicodeWidthStr::width(code);
            max_width = max_width.max(width);
            group.push((code, comment, width));
        } else {
            for (code, comment, width) in group.drain(..) {
                result.push_str(code);
                result.push_str(&" ".repeat(max_width + 2 - width));
                result.push_str(comment);
            }
            max_width = 0;
            result.push_str(line);
        }
        start = end;
    }
    result
}

// Maps and lists have the same ownership rule. A post-comma block comment
// beside the next element leads it; other comments on the item line trail it.
fn trails_previous_item(comment: &CommentFacts, comma_end: Option<usize>, has_next: bool) -> bool {
    comment.same_line
        && !(has_next
            && !comment.line
            && comment.same_line_as_to
            && comma_end.is_some_and(|end| comment.start >= end))
}

// This walk is independent of CST construction. String interpolation comments
// stay in their opaque string token, and nested block comments stay in theirs.
fn collect_comment_spans(pair: Pair<'_, Rule>, spans: &mut Vec<Span>) {
    match pair.as_rule() {
        Rule::line_comment | Rule::block_comment => {
            let span = pair.as_span();
            spans.push(Span::new(span.start(), span.end()));
        }
        Rule::string => {}
        _ => {
            for child in pair.into_inner() {
                collect_comment_spans(child, spans);
            }
        }
    }
}

fn newline_count(source: &str) -> usize {
    let mut bytes = source.bytes().peekable();
    let mut count = 0;
    while let Some(byte) = bytes.next() {
        if byte == b'\r' {
            if bytes.peek() == Some(&b'\n') {
                bytes.next();
            }
            count += 1;
        } else if byte == b'\n' {
            count += 1;
        }
    }
    count
}

fn normalize_string_quotes(text: &str) -> String {
    if !text.starts_with('"') {
        return text.to_owned();
    }
    let inner = &text[1..text.len() - 1];
    let mut chars = inner.chars().peekable();
    let mut interpolation = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '$' if chars.peek() == Some(&'{') => {
                interpolation = true;
                break;
            }
            _ => {}
        }
    }
    if inner.contains(char::is_control) || interpolation {
        text.to_owned()
    } else {
        encode_string_literal(&unescape_string(inner)).unwrap_or_else(|| text.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formatter::{FormatConfig, cst::Span};

    fn token(source: &str, span: Span, rule: Rule) -> Token {
        let pair = super::super::parser::parse_rule_for_test(rule, &source[span.start..span.end])
            .unwrap()
            .next()
            .unwrap();
        let mut token = Token::from_pair(&pair);
        token.span = span;
        token
    }

    #[test]
    fn every_append_breaks_a_line_comment_before_writing_content() {
        let source = "1 # c\nx";
        let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
        for (action, expected) in [
            (0, "1  # c\n  x\n"),
            (1, "1  # c\n  ,x\n"),
            (2, "1  # c\n   x\n"),
            (3, "1  # c\n    x\n"),
        ] {
            let mut writer = Writer::from_comment_spans(
                &preprocessed,
                [Span::new(2, 5)],
                &FormatConfig::default(),
            );
            writer.token(&token(source, Span::new(0, 1), Rule::number));
            writer.append_inline_comment(1, false);
            match action {
                0 => {}
                1 => writer.comma(),
                2 => writer.space(),
                3 => writer.padding(2),
                _ => unreachable!(),
            }
            writer.token(&token(source, Span::new(6, 7), Rule::identifier));
            assert_eq!(writer.finish(), expected, "append action {action}");
        }
    }

    #[test]
    fn heredoc_continuations_use_current_indent_without_extra_layout_space() {
        let preprocessed =
            crate::heredoc::preprocess_heredocs("<<EOT\nline # body  \nEOT\n+x").unwrap();
        let source = preprocessed.transformed_source();
        let end = source.len() - 3;
        for (action, suffix) in [
            (0, "x"),
            (1, "x"),
            (2, "x"),
            (3, "x"),
            (4, "x"),
            (5, "x"),
            (6, "+ x"),
            (7, ",x"),
            (8, "x"),
        ] {
            let mut writer =
                Writer::from_comment_spans(&preprocessed, [], &FormatConfig::default());
            writer.indent_more();
            writer.indent_more();
            writer.indent();
            writer.token(&token(source, Span::new(0, end), Rule::string));
            match action {
                0 => {}
                1 => writer.space(),
                2 => writer.padding(3),
                3 => writer.indent(),
                4 => writer.newline(),
                5 => {
                    writer.space();
                    writer.padding(3);
                    writer.indent();
                    writer.newline();
                    writer.indent();
                }
                6 => writer.binary_operator(&token(
                    source,
                    Span::new(end + 1, end + 2),
                    Rule::plus_op,
                )),
                7 => writer.comma(),
                8 => writer.indent_less(),
                _ => unreachable!(),
            }
            writer.token(&token(
                source,
                Span::new(end + 2, end + 3),
                Rule::identifier,
            ));
            let indent = "  ".repeat(writer.indent);
            assert_eq!(
                writer.finish(),
                format!("    <<EOT\nline # body  \nEOT\n{indent}{suffix}\n"),
                "append action {action}"
            );
        }
    }

    #[test]
    fn whole_multiline_items_keep_heredoc_state_when_sorted_and_joined() {
        let preprocessed = crate::heredoc::preprocess_heredocs("<<EOT\nbody\nEOT\nx").unwrap();
        let source = preprocessed.transformed_source();
        let end = source.len() - 2;
        let mut writer = Writer::from_comment_spans(&preprocessed, [], &FormatConfig::default());
        writer.indent_more();
        writer.begin_items("", true);
        writer.token(&token(
            source,
            Span::new(end + 1, end + 2),
            Rule::identifier,
        ));
        writer.newline();
        writer.end_item("b");
        writer.token(&token(source, Span::new(0, end), Rule::string));
        writer.end_item("a");
        writer.finish_items();
        assert_eq!(writer.finish(), "<<EOT\nbody\nEOT\n  x\n");
    }

    #[test]
    fn current_line_prefix_stops_at_closed_fragments() {
        let preprocessed = crate::heredoc::preprocess_heredocs("").unwrap();
        for line_end in [LineEnd::LineComment, LineEnd::Heredoc] {
            let mut writer =
                Writer::from_comment_spans(&preprocessed, [], &FormatConfig::default());
            writer.append("it's", line_end);
            assert_eq!(writer.current_line_prefix().as_deref(), Some(""));
            writer.begin_items(", ", false);
            writer.append("upper(", LineEnd::Open);
            assert_eq!(writer.current_line_prefix().as_deref(), Some("upper("));
            writer.append("it's", line_end);
            writer.end_item("first");
            writer.append("upper(", LineEnd::Open);
            assert_eq!(writer.current_line_prefix().as_deref(), Some(", upper("));
        }
    }

    #[test]
    fn current_line_prefix_requires_a_settled_sorted_item() {
        let preprocessed = crate::heredoc::preprocess_heredocs("").unwrap();
        let mut writer = Writer::from_comment_spans(&preprocessed, [], &FormatConfig::default());
        writer.append("let value = [", LineEnd::Open);
        writer.begin_items(", ", true);
        writer.append("upper(", LineEnd::Open);
        assert_eq!(writer.current_line_prefix(), None);
        writer.append("\n  ", LineEnd::Open);
        assert_eq!(writer.current_line_prefix().as_deref(), Some("  "));
    }

    #[test]
    fn comment_offsets_follow_implicit_newlines() {
        let source = "1 # first\n# second";
        let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
        let mut writer = Writer::from_comment_spans(
            &preprocessed,
            [Span::new(2, 9), Span::new(10, 18)],
            &FormatConfig::default(),
        );
        writer.token(&token(source, Span::new(0, 1), Rule::number));
        writer.append_inline_comment(99, false);
        writer.append_inline_comment(99, false);
        assert_eq!(writer.finish(), "1  # first\n  # second\n");
    }

    #[test]
    fn whole_items_keep_line_comment_state_when_joined() {
        let source = "b # c\na";
        let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
        let mut writer =
            Writer::from_comment_spans(&preprocessed, [Span::new(2, 5)], &FormatConfig::default());
        writer.begin_items(", ", false);
        writer.token(&token(source, Span::new(0, 1), Rule::identifier));
        writer.append_inline_comment(1, false);
        writer.end_item("b");
        writer.token(&token(source, Span::new(6, 7), Rule::identifier));
        writer.end_item("a");
        writer.finish_items();
        assert_eq!(writer.finish(), "b  # c\n  , a\n");
    }

    #[test]
    fn whole_items_sort_stably_and_keep_leading_comments() {
        let source = "/* b */ b, a, c";
        let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
        let mut writer =
            Writer::from_comment_spans(&preprocessed, [Span::new(0, 7)], &FormatConfig::default());
        writer.begin_items(", ", true);
        writer.inline_before(8);
        writer.token(&token(source, Span::new(8, 9), Rule::identifier));
        writer.end_item("second");
        writer.token(&token(source, Span::new(11, 12), Rule::identifier));
        writer.end_item("first");
        writer.token(&token(source, Span::new(14, 15), Rule::identifier));
        writer.end_item("second");
        writer.finish_items();
        assert_eq!(writer.finish(), "a, /* b */ b, c\n");
    }

    #[test]
    fn finish_writes_comments_never_requested_by_a_rule() {
        let preprocessed = crate::heredoc::preprocess_heredocs("# first\n/* last */").unwrap();
        let writer = Writer::from_comment_spans(
            &preprocessed,
            [Span::new(0, 7), Span::new(8, 18)],
            &FormatConfig::default(),
        );
        assert_eq!(writer.finish(), "# first\n/* last */\n");
    }

    #[test]
    fn gap_facts_count_pest_newlines_outside_comment_bodies() {
        let source = "{ /* a\r\nb */ # c\r\n\r\n/* d */\r\n}";
        let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
        let spans = ["/* a\r\nb */", "# c", "/* d */"].map(|text| {
            let start = source.find(text).unwrap();
            Span::new(start, start + text.len())
        });
        let writer = Writer::from_comment_spans(&preprocessed, spans, &FormatConfig::default());
        let facts = writer.gap(1, source.len() - 1);
        assert_eq!(facts.comments.len(), 3);
        assert!(facts.comments[0].same_line);
        assert!(facts.comments[1].same_line);
        assert!(facts.comments[1].line);
        assert!(!facts.comments[2].same_line);
        assert!(facts.comments[2].blank_before);
        assert!(facts.has_newline);
        assert!(!facts.blank_before_to);
        assert_eq!(writer.finish(), "/* a\r\nb */\n# c\n/* d */\n");
    }
}
