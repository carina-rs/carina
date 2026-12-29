//! The only owner and emitter of comments and formatted text.

use std::collections::VecDeque;

use super::config::FormatConfig;
use super::cst::{Span, Token};
use crate::parser::{encode_string_literal, unescape_string};

// Neither comments nor their text can be taken out of the writer. Each removal
// from this queue is paired with an append to output in this module.
#[derive(Debug)]
struct Comment {
    span: Span,
    text: String,
    line: bool,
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

#[derive(Debug, Clone, Copy)]
pub(super) enum ListPart {
    Leading,
    Element,
    Comma,
    Trailing,
    Tail,
}

struct Piece {
    index: usize,
    key: String,
    part: ListPart,
    written: Written,
}

// Preserve lexical and whitespace state together with each fragment's bytes.
struct Written {
    text: String,
    content_end: usize,
    line_comment: bool,
}

#[derive(Default)]
struct RenderedItem {
    key: String,
    leading: Vec<Written>,
    element: Vec<Written>,
    comma: Vec<Written>,
    trailing: Vec<Written>,
}

struct Sequence {
    prefix: Written,
    pieces: Vec<Piece>,
    multiline: bool,
}

pub(super) struct Writer {
    output: String,
    // Whitespace belonging to comment text is content, not layout to trim.
    content_end: usize,
    line_comment: bool,
    source: String,
    comments: VecDeque<Comment>,
    indent: usize,
    indent_unit: String,
    sequences: Vec<Sequence>,
}

impl std::fmt::Debug for Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Writer")
            .field("unwritten_comments", &self.comments.len())
            .finish_non_exhaustive()
    }
}

impl Writer {
    pub fn new(source: &str, config: &FormatConfig) -> Self {
        Self {
            output: String::new(),
            content_end: 0,
            line_comment: false,
            source: source.to_owned(),
            comments: VecDeque::new(),
            indent: 0,
            indent_unit: config.indent_string(),
            sequences: Vec::new(),
        }
    }

    pub fn collect_comment(&mut self, span: Span) {
        let text = self.source[span.start..span.end].to_owned();
        let line = !text.starts_with("/*");
        debug_assert!(
            self.comments
                .back()
                .is_none_or(|last| last.span.end <= span.start)
        );
        self.comments.push_back(Comment { span, text, line });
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
        let mut gap = Gap::default();
        let mut cursor = from;
        let mut crossed_newline = false;
        let start = self.comments.partition_point(|c| c.span.start < from);
        let end = self.comments.partition_point(|c| c.span.start < to);
        for comment in self.comments.range(start..end) {
            let newlines = newline_count(&self.source[cursor..comment.span.start]);
            crossed_newline |= newlines > 0;
            gap.comments.push(CommentFacts {
                start: comment.span.start,
                end: comment.span.end,
                line: comment.line,
                same_line: !crossed_newline,
                same_line_as_to: false,
                blank_before: newlines > 1,
            });
            cursor = comment.span.end;
        }
        let newlines = newline_count(&self.source[cursor..to]);
        gap.blank_before_to = newlines > 1;
        gap.has_newline = crossed_newline || newlines > 0;
        let mut newline_after = newlines > 0;
        for i in (0..gap.comments.len()).rev() {
            gap.comments[i].same_line_as_to = !newline_after;
            if i > 0 {
                newline_after |=
                    newline_count(&self.source[gap.comments[i - 1].end..gap.comments[i].start]) > 0;
            }
        }
        gap
    }

    pub fn token(&mut self, token: &Token) {
        self.inline_before(token.span.start);
        self.append(&normalize_string_quotes(&token.text), false);
        self.content_end = self.output.len();
    }

    /// Emit comments before an operator before deciding whether the operator is
    /// at the start of a continuation line, matching expression formatting.
    pub fn binary_operator(&mut self, token: &Token) {
        self.inline_before(token.span.start);
        if self.line_has_content() {
            self.trim_inline_space();
            self.append(" ", false);
        }
        self.token(token);
        self.append(" ", false);
    }

    pub fn space(&mut self) {
        if self.line_has_content() && !self.output.ends_with([' ', '\t']) {
            self.append(" ", false);
        }
    }

    pub fn padding(&mut self, count: usize) {
        self.append(&" ".repeat(count), false);
    }

    pub fn indent(&mut self) {
        if !self.line_has_content() {
            self.trim_inline_space();
            self.append(&self.indent_unit.repeat(self.indent), false);
        }
    }

    pub fn newline(&mut self) {
        self.trim_inline_space();
        if !self.output.ends_with('\n') {
            self.output.push('\n');
        }
        self.line_comment = false;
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
            self.append("\n", false);
        }
    }

    /// The sole content append primitive. A line comment owns the rest of its
    /// line, including when fragments are moved or joined after list sorting.
    fn append(&mut self, text: &str, line_comment: bool) {
        if text.is_empty() {
            return;
        }
        if self.line_comment && !text.starts_with(['\n', '\r']) {
            self.newline();
            self.output
                .push_str(&self.indent_unit.repeat(self.indent + 1));
        }
        self.output.push_str(text);
        self.line_comment = line_comment;
    }

    fn take_output(&mut self) -> Written {
        Written {
            text: std::mem::take(&mut self.output),
            content_end: std::mem::take(&mut self.content_end),
            line_comment: std::mem::take(&mut self.line_comment),
        }
    }

    fn append_written(&mut self, written: Written) {
        self.append(&written.text, written.line_comment);
        if written.content_end > 0 {
            self.content_end = self.output.len() - written.text.len() + written.content_end;
        }
    }

    fn line_has_content(&self) -> bool {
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

    // Queue removal always writes the complete comment to the private output.
    fn append_inline_comment(&mut self, spaces: usize, continuation: bool) {
        if let Some(comment) = self.comments.pop_front() {
            if self.line_has_content() {
                self.trim_inline_space();
                self.append(&" ".repeat(spaces), false);
            }
            self.append(&comment.text, comment.line);
            self.content_end = self.output.len();
            if continuation {
                if comment.line {
                    self.newline();
                    self.append(&self.indent_unit.repeat(self.indent + 1), false);
                } else {
                    self.space();
                }
            }
        }
    }

    fn append_own_comment(&mut self) {
        if let Some(comment) = self.comments.pop_front() {
            if !self.output.is_empty() {
                self.newline();
            }
            self.indent();
            self.append(&comment.text, comment.line);
            self.content_end = self.output.len();
            self.newline();
        }
    }

    pub fn inline_before(&mut self, to: usize) {
        while self.has_comment_before(to) {
            self.append_inline_comment(1, true);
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
            !c.same_line
                || (style == BlankLines::Map
                    && !tail
                    && !c.line
                    && c.same_line_as_to
                    && comma_end.is_some_and(|end| c.start >= end))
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

    /// Render list fragments in source order. Their attachment to an element
    /// is applied only after all fragments have been written.
    pub fn list_comments_before(&mut self, to: usize, multiline: bool, leading: bool) {
        while self.has_comment_before(to) {
            if leading && multiline {
                self.append_own_comment();
            } else if let Some(comment) = self.comments.pop_front() {
                if !leading {
                    self.append(" ", false);
                }
                self.append(&comment.text, comment.line);
                self.content_end = self.output.len();
                if leading {
                    self.append(" ", false);
                }
            }
        }
    }

    pub fn empty_list_comments_before(&mut self, to: usize) {
        let mut first = true;
        while self.has_comment_before(to) {
            if let Some(comment) = self.comments.pop_front() {
                if !first {
                    self.append(" ", false);
                }
                self.append(&comment.text, comment.line);
                self.content_end = self.output.len();
                first = false;
            }
        }
    }

    // Only a missing trailing list comma is synthesized by layout rules.
    pub fn comma(&mut self) {
        self.append(",", false);
    }

    pub fn begin_sequence(&mut self, multiline: bool) {
        let prefix = self.take_output();
        self.sequences.push(Sequence {
            prefix,
            pieces: Vec::new(),
            multiline,
        });
    }

    pub fn end_piece(&mut self, index: usize, key: String, part: ListPart) {
        let written = self.take_output();
        self.sequences
            .last_mut()
            .expect("open sequence")
            .pieces
            .push(Piece {
                index,
                key,
                part,
                written,
            });
    }

    /// Every written fragment is assigned to exactly one item or to the tail.
    /// Stable sorting and joining merely permutes these already-written bytes.
    pub fn finish_sequence(&mut self) {
        let sequence = self.sequences.pop().expect("open sequence");
        let mut groups = Vec::<RenderedItem>::new();
        let mut separators = Vec::new();
        let mut tail = Vec::new();
        for piece in sequence.pieces {
            if matches!(piece.part, ListPart::Tail) {
                tail.push(piece.written);
                continue;
            }
            if matches!(piece.part, ListPart::Comma) && !sequence.multiline {
                separators.push(piece.written);
                continue;
            }
            if groups.len() <= piece.index {
                groups.resize_with(piece.index + 1, RenderedItem::default);
            }
            let group = &mut groups[piece.index];
            match piece.part {
                ListPart::Leading => group.leading.push(piece.written),
                ListPart::Element => {
                    group.key = piece.key;
                    group.element.push(piece.written);
                }
                ListPart::Comma => group.comma.push(piece.written),
                ListPart::Trailing => group.trailing.push(piece.written),
                ListPart::Tail => unreachable!(),
            }
        }
        // Preserve even an unfinished fragment if finish() closes the sequence.
        let unfinished = self.take_output();
        if !unfinished.text.is_empty() {
            tail.push(unfinished);
        }
        groups.sort_by(|a, b| a.key.cmp(&b.key));
        let mut separators = separators.into_iter();
        self.append_written(sequence.prefix);
        for (i, group) in groups.into_iter().enumerate() {
            if i > 0 {
                if sequence.multiline {
                    self.newline();
                } else {
                    self.append_written(separators.next().expect("one real comma per separator"));
                    self.append(" ", false);
                }
            }
            for written in group
                .leading
                .into_iter()
                .chain(group.element)
                .chain(group.comma)
                .chain(group.trailing)
            {
                self.append_written(written);
            }
        }
        // No fragment, including a separator, can be silently discarded.
        for separator in separators {
            self.append_written(separator);
        }
        if !tail.is_empty() {
            if sequence.multiline {
                self.newline();
            }
            for written in tail {
                self.append_written(written);
            }
        }
    }

    pub fn finish(mut self) -> String {
        while !self.sequences.is_empty() {
            self.finish_sequence();
        }
        self.indent = 0;
        while !self.comments.is_empty() {
            self.append_own_comment();
        }
        self.trim_inline_space();
        while self.output.ends_with('\n') {
            self.output.pop();
        }
        self.append("\n", false);
        self.output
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

    #[test]
    fn every_append_breaks_a_line_comment_before_writing_content() {
        let source = "1 # c\nx";
        for (action, expected) in [
            (0, "1 # c\n  x\n"),
            (1, "1 # c\n  ,x\n"),
            (2, "1 # c\n   x\n"),
            (3, "1 # c\n    x\n"),
        ] {
            let mut writer = Writer::new(source, &FormatConfig::default());
            writer.collect_comment(Span::new(2, 5));
            writer.token(&Token::new("1".into(), Span::new(0, 1)));
            writer.list_comments_before(6, false, false);
            match action {
                0 => {}
                1 => writer.comma(),
                2 => writer.space(),
                3 => writer.padding(2),
                _ => unreachable!(),
            }
            writer.token(&Token::new("x".into(), Span::new(6, 7)));
            assert_eq!(writer.finish(), expected, "append action {action}");
        }
    }

    #[test]
    fn sequence_reassembly_keeps_each_fragments_line_comment_state() {
        let source = "1 # c1\n/* c2 */";
        let mut writer = Writer::new(source, &FormatConfig::default());
        for text in ["# c1", "/* c2 */"] {
            let start = source.find(text).unwrap();
            writer.collect_comment(Span::new(start, start + text.len()));
        }
        writer.begin_sequence(false);
        writer.token(&Token::new("1".into(), Span::new(0, 1)));
        writer.end_piece(0, String::new(), ListPart::Element);
        writer.list_comments_before(7, false, false);
        writer.end_piece(0, String::new(), ListPart::Trailing);
        writer.list_comments_before(source.len(), false, false);
        writer.end_piece(0, String::new(), ListPart::Trailing);
        writer.finish_sequence();
        assert_eq!(writer.finish(), "1 # c1\n   /* c2 */\n");
    }

    #[test]
    fn finish_writes_comments_never_requested_by_a_rule() {
        let mut writer = Writer::new("# first\n/* last */", &FormatConfig::default());
        writer.collect_comment(Span::new(0, 7));
        writer.collect_comment(Span::new(8, 18));
        assert_eq!(writer.finish(), "# first\n/* last */\n");
    }

    #[test]
    fn gap_facts_count_pest_newlines_outside_comment_bodies() {
        let source = "{ /* a\r\nb */ # c\r\n\r\n/* d */\r\n}";
        let mut writer = Writer::new(source, &FormatConfig::default());
        for text in ["/* a\r\nb */", "# c", "/* d */"] {
            let start = source.find(text).unwrap();
            writer.collect_comment(Span::new(start, start + text.len()));
        }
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
