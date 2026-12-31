//! Placement and conservation tests shared by every formatter construct.

use std::collections::BTreeSet;
use std::ops::Range;

use pest::iterators::{Pair, Pairs};
use unicode_width::UnicodeWidthStr;

use super::parser::{self, Rule};
use super::{FormatConfig, format};

fn comments(source: &str) -> Vec<String> {
    let preprocessed = crate::heredoc::preprocess_heredocs(source).unwrap();
    parsed_comments(parser::parse(preprocessed.transformed_source()).expect("test source parses"))
}

fn comment_pairs(pairs: Pairs<'_, Rule>, opaque_strings: bool) -> Vec<Pair<'_, Rule>> {
    fn collect<'a>(pair: Pair<'a, Rule>, out: &mut Vec<Pair<'a, Rule>>, opaque_strings: bool) {
        if matches!(pair.as_rule(), Rule::line_comment | Rule::block_comment) {
            out.push(pair);
        } else if !opaque_strings || pair.as_rule() != Rule::string {
            for child in pair.into_inner() {
                collect(child, out, opaque_strings);
            }
        }
    }
    let mut result = Vec::new();
    for pair in pairs {
        collect(pair, &mut result, opaque_strings);
    }
    result
}

fn parsed_comments(pairs: Pairs<'_, Rule>) -> Vec<String> {
    comment_pairs(pairs, false)
        .into_iter()
        .map(|pair| pair.as_str().to_owned())
        .collect()
}

fn assert_trailing_comment_alignment(output: &str) {
    let preprocessed = crate::heredoc::preprocess_heredocs(output).unwrap();
    let pairs = parser::parse(preprocessed.transformed_source()).unwrap();
    let mut line_starts = vec![0];
    line_starts.extend(output.match_indices('\n').map(|(offset, _)| offset + 1));
    let trailing: Vec<_> = comment_pairs(pairs, true)
        .into_iter()
        .filter(|pair| pair.as_rule() == Rule::line_comment)
        .filter_map(|pair| {
            let start = preprocessed.original_byte(pair.as_span().start());
            let line = line_starts.partition_point(|offset| *offset <= start) - 1;
            let prefix = &output[line_starts[line]..start];
            let code = prefix.trim_end_matches([' ', '\t']);
            (!code.is_empty()).then(|| {
                (
                    line,
                    UnicodeWidthStr::width(code),
                    UnicodeWidthStr::width(prefix),
                )
            })
        })
        .collect();
    for group in trailing.chunk_by(|a, b| a.0 + 1 == b.0) {
        let expected = group.iter().map(|(_, code, _)| code).max().unwrap() + 2;
        for (line, _, column) in group {
            assert_eq!(*column, expected, "comment on line {}:\n{output}", line + 1);
        }
    }
}

fn assert_format(source: &str, expected: &str) {
    assert_format_with_comment_order(source, expected, false);
}

fn assert_sorted_format(source: &str, expected: &str) {
    assert_format_with_comment_order(source, expected, true);
}

fn assert_format_with_comment_order(source: &str, expected: &str, sorted: bool) {
    let config = FormatConfig::default();
    let actual = format(source, &config).unwrap_or_else(|e| panic!("{source}\n{e}"));
    assert_eq!(actual, expected, "source:\n{source}");
    assert_eq!(format(&actual, &config).unwrap(), actual, "idempotency");
    assert_trailing_comment_alignment(&actual);
    let mut before = comments(source);
    let mut after = comments(&actual);
    if sorted {
        before.sort();
        after.sort();
    }
    assert_eq!(
        after, before,
        "every comment must occur exactly once, in order"
    );
}

#[test]
fn trailing_comments_follow_physical_output_lines() {
    for (case, source, expected) in [
        (
            "1a",
            "mock.test.Resource {\n  a = 'x' # 1\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'     # 1\n  b = 'yyyy'  # 2\n}\n",
        ),
        (
            "1b",
            "mock.test.Resource {\n  a = 'x' # 1\n  b = 'yyyyyy'\n  c = 'zzz' # 3\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n  b = 'yyyyyy'\n  c = 'zzz'  # 3\n}\n",
        ),
        (
            "1c",
            "mock.test.Resource {\n  a = 'x' # 1\n\n  b = 'yyyyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n\n  b = 'yyyyyy'  # 2\n}\n",
        ),
        (
            "1d",
            "mock.test.Resource {\n  a = 'x' # 1\n  # own\n  b = 'yyyyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n  # own\n  b = 'yyyyyy'  # 2\n}\n",
        ),
        (
            "1e",
            "mock.test.Resource {\n  a = 'x' # 1\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n}\n",
        ),
        (
            "2a",
            "mock.test.Resource { # why\n  tags = { # t\n    Name = 'x' # n\n  } # end\n} # out\n",
            "mock.test.Resource {  # why\n  tags = {            # t\n    Name = 'x'        # n\n  }                   # end\n}                     # out\n",
        ),
        (
            "2b",
            "mock.test.Resource {\n  a = 1 # a\n  tags = { # t\n    Name = 'x' # n\n  } # end\n  z = 'long value' # z\n}\n",
            "mock.test.Resource {\n  a = 1  # a\n\n  tags = {      # t\n    Name = 'x'  # n\n  }             # end\n\n  z = 'long value'  # z\n}\n",
        ),
        (
            "2c",
            "mock.test.Resource {\n  rule { # r1\n    id = 1 # id\n  } # e1\n  rule { # r2\n    identifier = 2 # id\n  } # e2\n}\n",
            "mock.test.Resource {\n  rule {            # r1\n    id = 1          # id\n  }                 # e1\n  rule {            # r2\n    identifier = 2  # id\n  }                 # e2\n}\n",
        ),
        (
            "2d",
            "let a = 'x' # 1\nlet bbb = 'yyyy' # 2\n",
            "let a = 'x'  # 1\n\nlet bbb = 'yyyy'  # 2\n",
        ),
        (
            "2e",
            "exports { # e\n  a: Int = 1 # a\n  bbb = 2 # b\n} # end\n\narguments { # g\n  a: Int # a\n  b: String = 'x' # b\n  c: Int { # c\n    default = 1 # d\n  } # ce\n}\n",
            "exports {       # e\n  a  : Int = 1  # a\n  bbb = 2       # b\n}               # end\n\narguments {        # g\n  a: Int           # a\n  b: String = 'x'  # b\n  c: Int {         # c\n    default = 1    # d\n  }                # ce\n}\n",
        ),
        (
            "2f",
            "for x in xs { # f\n  let a = x # a\n  child {} # r\n} # fe\n\nif true { # i\n  let a = 1 # a\n  a # r\n} else { # e\n  let bbb = 1 # b\n  bbb # r\n} # ie\n\nfn f(x: Int) { # fn\n  let s = x # s\n  s # r\n} # fne\n",
            "for x in xs {  # f\n  let a = x    # a\n  child {}     # r\n}              # fe\n\nif true {      # i\n  let a = 1    # a\n  a            # r\n} else {       # e\n  let bbb = 1  # b\n  bbb          # r\n}              # ie\n\nfn f(x: Int) {  # fn\n  let s = x     # s\n  s             # r\n}               # fne\n",
        ),
        (
            "3",
            "mock.test.Resource {\n  a = 'x'          # 1\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'     # 1\n  b = 'yyyy'  # 2\n}\n",
        ),
        (
            "4a",
            "let xs = [\n  'a', # a\n  'bbbbbbb', # b\n]\n",
            "let xs = [\n  'a',        # a\n  'bbbbbbb',  # b\n]\n",
        ),
        (
            "4b",
            "let xs = [\n  'a', # a\n  'b',\n]\n",
            "let xs = [\n  'a',  # a\n  'b',\n]\n",
        ),
        (
            "4c",
            "let xs = [ # open\n  'a', # a\n] # close\n",
            "let xs = [\n  # open\n  'a',  # a\n]       # close\n",
        ),
        (
            "4d",
            "let xs = [\n  'a', # a\n\n  'bbbbbbb', # b\n]\n",
            "let xs = [\n  'a',        # a\n  'bbbbbbb',  # b\n]\n",
        ),
        (
            "4e",
            "mock.test.Resource {\n  a = 1 # a\n  xs = [ # o\n    'x', # x\n    { # m\n      k = 'v' # k\n    }, # me\n  ] # c\n  z = 1 # z\n}\n",
            "mock.test.Resource {\n  a  = 1  # a\n  xs = [\n    # o\n    'x',       # x\n    {          # m\n      k = 'v'  # k\n    },         # me\n  ]            # c\n  z  = 1       # z\n}\n",
        ),
        (
            "4f",
            "mock.test.Resource {\n  directives {\n    depends_on = [\n      zebraaaa, # z\n      b, # b\n    ]\n  }\n}\n",
            "mock.test.Resource {\n  directives {\n    depends_on = [\n      b,         # b\n      zebraaaa,  # z\n    ]\n  }\n}\n",
        ),
        (
            "5a",
            "mock.test.Resource {\n  a = '日本語' # j\n  b = 'abcdefgh' # k\n}\n",
            "mock.test.Resource {\n  a = '日本語'    # j\n  b = 'abcdefgh'  # k\n}\n",
        ),
        (
            "5b",
            "mock.test.Resource {\n  a = 'é' # combining\n  b = '😀' # emoji\n  c = '👨‍👩‍👧' # zwj\n  d = 'x' # x\n}\n",
            "mock.test.Resource {\n  a = 'é'   # combining\n  b = '😀'  # emoji\n  c = '👨‍👩‍👧'  # zwj\n  d = 'x'   # x\n}\n",
        ),
        (
            "5c",
            "mock.test.Resource {\n  a = '①→…' # j\n  b = 'abc' # k\n}\n",
            "mock.test.Resource {\n  a = '①→…'  # j\n  b = 'abc'  # k\n}\n",
        ),
        (
            "5d",
            "mock.test.Resource {\n  a = 'x\ty' # tab\n  b = 'xxxxx' # k\n}\n",
            "mock.test.Resource {\n  a = 'x\ty'    # tab\n  b = 'xxxxx'  # k\n}\n",
        ),
        (
            "6a",
            "mock.test.Resource {\n  ab = 'x' # 1\n  id = # why\n  'x'\n}\n",
            "mock.test.Resource {\n  ab = 'x'  # 1\n  id =      # why\n    'x'\n}\n",
        ),
        (
            "6b",
            "mock.test.Resource {\n  ab = 'x' # 1\n  n = 1 + # c\n  2 # d\n}\n",
            "mock.test.Resource {\n  ab = 'x'  # 1\n  n  = 1 +  # c\n    2       # d\n}\n",
        ),
        ("6c", "let n = 1 + # c\n2\n", "let n = 1 +  # c\n  2\n"),
        (
            "6d",
            "let x = f(1, # a\n  22222 # b\n) # c\n",
            "let x = f(1,  # a\n  22222       # b\n  )           # c\n",
        ),
        (
            "6e",
            "mock.test.Resource {\n  ab = 'x' # 1\n  id = # 2\n  # 3\n  'yyyy' # 4\n}\n",
            "mock.test.Resource {\n  ab = 'x'  # 1\n  id =      # 2\n    # 3\n    'yyyy'  # 4\n}\n",
        ),
        (
            "7a",
            "mock.test.Resource {\n  a = 'x' // 1\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'     // 1\n  b = 'yyyy'  # 2\n}\n",
        ),
        (
            "7b",
            "mock.test.Resource {\n  a = 'x' # 1\n  b = 'yyyyyy' /* 2 */\n  c = 'zzz' # 3\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n  b = 'yyyyyy'  /* 2 */\n  c = 'zzz'  # 3\n}\n",
        ),
        (
            "7c",
            "mock.test.Resource {\n  a = 'x' /* 1 */ # 2\n  b = 'yyyy' # 3\n}\n",
            "mock.test.Resource {\n  a = 'x'  /* 1 */  # 2\n  b = 'yyyy'        # 3\n}\n",
        ),
        (
            "7d",
            "let xs = [\n  'a', /* a */\n  'bbbb', # b\n]\n",
            "let xs = [\n  'a',  /* a */\n  'bbbb',  # b\n]\n",
        ),
        (
            "7e",
            "mock.test.Resource {\n  a = 'x' # 1\n  b = 1 /* one\ntwo */ # 2\n  c = 'yyyy' # 3\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n  b = 1  /* one\ntwo */        # 2\n  c = 'yyyy'  # 3\n}\n",
        ),
        (
            "8a",
            "mock.test.Resource {\n  a = 'x' # 1\n  h = <<EOT\nbody # not a comment\nEOT\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n  h = <<EOT\nbody # not a comment\nEOT\n  b = 'yyyy'  # 2\n}\n",
        ),
        (
            "8a2",
            "mock.test.Resource {\n  a = 'x' # 1\n  h = <<EOT\none # not a comment\ntwo\nEOT\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n  h = <<EOT\none # not a comment\ntwo\nEOT\n  b = 'yyyy'  # 2\n}\n",
        ),
        (
            "8b",
            "mock.test.Resource {\n  a = 'x' # 1\n  xs = [\n    1,\n    2,\n  ] # end\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a  = 'x'  # 1\n  xs = [\n    1,\n    2,\n  ]            # end\n  b  = 'yyyy'  # 2\n}\n",
        ),
        (
            "8c",
            "mock.test.Resource {\n  a = 'x # no' # 1\n  b = 'y' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x # no'  # 1\n  b = 'y'       # 2\n}\n",
        ),
        (
            "8d",
            "mock.test.Resource {\n  a = 'x' # 1\n  longer_name = 'y'\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a           = 'x'  # 1\n  longer_name = 'y'\n  b           = 'yyyy'  # 2\n}\n",
        ),
        (
            "8e",
            "mock.test.Resource {\n  a = 'x' # 1\n  s = \"one\ntwo\" # s\n  b = 'yyyy' # 2\n}\n",
            "mock.test.Resource {\n  a = 'x'  # 1\n  s = \"one\ntwo\"          # s\n  b = 'yyyy'  # 2\n}\n",
        ),
        (
            "combining",
            "mock.test.Resource {\n  a = 'é' # combining\n  b = '😀' // emoji\n}\n",
            "mock.test.Resource {\n  a = 'é'   # combining\n  b = '😀'  // emoji\n}\n",
        ),
        (
            "single-line-list-block-comment",
            "let xs = ['a', /* a */ 'b' /* b */]\n",
            "let xs = ['a', /* a */ 'b' /* b */]\n",
        ),
        (
            "block-comment-in-expression",
            "let n = 1 /* c */ + 2 # tail\n",
            "let n = 1 /* c */ + 2  # tail\n",
        ),
        (
            "block-comment-before-line-comment-mid-item",
            "mock.test.Resource {\n  a = (1 + # 1\n  /* x */ # 2\n  22222222) # 3\n}\n",
            "mock.test.Resource {\n  a = (1 +     # 1\n    /* x */    # 2\n    22222222)  # 3\n}\n",
        ),
        (
            "single-break-after-equals",
            "let id = # why\n'x'\n",
            "let id =  # why\n  'x'\n",
        ),
        (
            "block-comment-only-splits",
            "mock.test.Resource {\n  a = 'x' # a\n  /* own */\n  b = 'longer' // b\n}\n",
            "mock.test.Resource {\n  a = 'x'  # a\n  /* own */\n  b = 'longer'  // b\n}\n",
        ),
        (
            "control",
            "mock.test.Resource {\n  a = 'x\u{7}y' # control\n  b = 'xxxxx' # b\n}\n",
            "mock.test.Resource {\n  a = 'x\u{7}y'    # control\n  b = 'xxxxx'  # b\n}\n",
        ),
    ] {
        assert_format_with_comment_order(source, expected, case == "4f");
    }
}

#[test]
fn every_block_kind_uses_the_same_comment_placement() {
    // The head and tail include any enclosing blocks, already formatted.
    let cases = [
        ("mock.test.Resource ", "\n", "a = 1", 0, false),
        ("let r = mock.test.Resource ", "\n", "a = 1", 0, false),
        ("let r = read mock.test.Resource ", "\n", "a = 1", 0, false),
        ("provider mock ", "\n", "a = 1", 0, false),
        ("let p = provider mock ", "\n", "a = 1", 0, false),
        ("backend local ", "\n", "a = 1", 0, false),
        ("let m = use ", "\n", "source = './module'", 0, false),
        (
            "let s = upstream_state ",
            "\n",
            "source = './state'",
            0,
            false,
        ),
        ("child ", "\n", "a = 1", 0, false),
        ("let m = child ", "\n", "a = 1", 0, false),
        (
            "mock.test.Resource {\n  directives ",
            "\n}\n",
            "a = 1",
            1,
            false,
        ),
        ("let m = ", "\n", "a = 1", 0, false),
        ("arguments ", "\n", "a: Int", 0, false),
        ("arguments {\n  a: Int ", "\n}\n", "default = 1", 1, false),
        (
            "arguments {\n  a: Int {\n    validation ",
            "\n  }\n}\n",
            "condition = true",
            2,
            false,
        ),
        ("attributes ", "\n", "a = 1", 0, false),
        ("exports ", "\n", "a = 1", 0, false),
        ("let w = wait target ", "\n", "timeout = 1s", 0, false),
        ("import ", "\n", "id = 'r'", 0, false),
        ("removed ", "\n", "from = mock.test.Resource 'r'", 0, false),
        ("moved ", "\n", "to = mock.test.Resource 'r'", 0, false),
        ("fn f() ", "\n", "1", 0, true),
        ("for x in xs ", "\n", "child {}", 0, true),
        ("if true ", "\n", "1", 0, true),
        ("if true {\n  1\n} else ", "\n", "1", 0, false),
    ];
    for (head, tail, item, level, requires_item) in cases {
        let indent = "  ".repeat(level + 1);
        let close_indent = "  ".repeat(level);
        for comment in ["# c", "// c", "/* c */"] {
            let second = comment.replace('c', "c2");
            for (body, expected_body, has_item) in [
                (
                    format!(" {comment}\n\n\n{item}"),
                    format!("  {comment}\n{indent}{item}\n"),
                    true,
                ),
                (
                    format!(" {comment}\n\n{second}\n{item}"),
                    format!("  {comment}\n{indent}{second}\n{indent}{item}\n"),
                    true,
                ),
                (
                    format!(" {comment}\n{item}"),
                    format!("  {comment}\n{indent}{item}\n"),
                    true,
                ),
                (
                    format!("\n{comment}\n{item}"),
                    format!("\n{indent}{comment}\n{indent}{item}\n"),
                    true,
                ),
                (
                    format!("\n{item} {comment}\n"),
                    format!("\n{indent}{item}  {comment}\n"),
                    true,
                ),
                (
                    format!("\n{item}\n{comment}\n"),
                    format!("\n{indent}{item}\n{indent}{comment}\n"),
                    true,
                ),
                (
                    format!("\n{comment}\n"),
                    format!("\n{indent}{comment}\n"),
                    false,
                ),
                (format!(" {comment}\n"), format!("  {comment}\n"), false),
            ] {
                let source = format!("{head}{{{body}}}{tail}");
                if requires_item && !has_item {
                    assert!(
                        format(&source, &FormatConfig::default()).is_err(),
                        "a body item is required:\n{source}"
                    );
                } else {
                    assert_format(
                        &source,
                        &format!("{head}{{{expected_body}{close_indent}}}{tail}"),
                    );
                }
            }
        }
    }
}

#[test]
fn opening_brace_comments_precede_a_same_line_item() {
    assert_format(
        "mock.test.Resource { /* c */ a = 1 }",
        "mock.test.Resource {  /* c */\n  a = 1\n}\n",
    );
    assert_format(
        "let m = { a = 1, /* c */ b = 2 }",
        "let m = {\n  a = 1\n  /* c */\n  b = 2\n}\n",
    );
}

#[test]
fn comments_at_inline_expression_and_type_tokens() {
    for (source, expected) in [
        (
            "let x = f(/* open */1/* comma */,/* next */2/* close */)",
            "let x = f( /* open */ 1 /* comma */ , /* next */ 2 /* close */ )\n",
        ),
        ("let x = f(1 # comma\n,2)", "let x = f(1  # comma\n  , 2)\n"),
        (
            "let x = items[/* index */0/* close */]",
            "let x = items[ /* index */ 0 /* close */ ]\n",
        ),
        (
            "let x = (items) /* field */ .value",
            "let x = (items) /* field */ .value\n",
        ),
        (
            "arguments { a /* key */ : /* type */ list /* open */ ( /* inner */ map /* map */ ( /* leaf */ String /* map close */ ) /* list close */ ) /* equals */ = /* value */ [] }",
            "arguments {\n  a /* key */ : /* type */ list /* open */ ( /* inner */ map /* map */ ( /* leaf */ String /* map close */ ) /* list close */ ) /* equals */ = /* value */ []\n}\n",
        ),
        (
            "arguments { mode: 'dev' /* left */ | /* right */ 'prod' }",
            "arguments {\n  mode: 'dev' /* left */ | /* right */ 'prod'\n}\n",
        ),
        (
            "attributes { config: struct {/* empty */} = {} }",
            "attributes {\n  config: struct { /* empty */ } = {}\n}\n",
        ),
        (
            "attributes { config: struct { a /* key */ : /* type */ String /* comma */ , b: Int } = {} }",
            "attributes {\n  config: struct { a /* key */ : /* type */ String /* comma */ , b: Int } = {}\n}\n",
        ),
        (
            "fn f(a /* key */ : /* type */ String /* equals */ = /* value */ 'x', /* next */ b) /* return */ : /* result */ String { a }",
            "fn f(a /* key */ : /* type */ String /* equals */ = /* value */ 'x', /* next */ b) /* return */ : /* result */ String {\n  a\n}\n",
        ),
        (
            "for /* for */ (i /* comma */, /* binding */ x) /* in */ in /* iterable */ xs /* body */ { child {} }",
            "for /* for */ (i /* comma */ , /* binding */ x) /* in */ in /* iterable */ xs /* body */ {\n  child {}\n}\n",
        ),
        (
            "if /* condition */ true /* body */ { 1 }",
            "if /* condition */ true /* body */ {\n  1\n}\n",
        ),
        (
            "import { to /* key */ = /* address */ mock.test.Resource /* name */ 'r' }",
            "import {\n  to /* key */ = /* address */ mock.test.Resource /* name */ 'r'\n}\n",
        ),
        (
            "provider /* provider */ mock /* body */ { /* tail */ }",
            "provider /* provider */ mock /* body */ {  /* tail */\n}\n",
        ),
    ] {
        assert_format(source, expected);
    }
    // Trivia is only inserted at positions the existing grammar accepts.
    assert!(format("let x = items. /* c */ value", &FormatConfig::default()).is_err());
}

#[test]
fn typed_entries_continue_every_head_line_at_the_same_indent() {
    assert_format(
        "fn f(a # key\n: # type\nString # equals\n= # value\n'x') { a }",
        "fn f(a    # key\n  :       # type\n  String  # equals\n  =       # value\n  'x') {\n  a\n}\n",
    );
    assert_format(
        "attributes { x: struct { a # key\n: # type\nString } = {} }",
        "attributes {\n  x: struct { a  # key\n    :            # type\n    String } = {}\n}\n",
    );
}

#[test]
fn keyword_as_struct_field_name_is_preserved() {
    assert_format(
        "attributes { x: struct { struct: String } = {} }",
        "attributes {\n  x: struct { struct: String } = {}\n}\n",
    );
}

#[test]
fn issue_4908_resource_and_statement_tails() {
    assert_format("let n = 'a' # c", "let n = 'a'  # c\n");
    for directives in ["directives {}", "directives { prevent_destroy = false }"] {
        let body = if directives == "directives {}" {
            "directives {}".to_owned()
        } else {
            "directives {\n    prevent_destroy = false\n  }".to_owned()
        };
        assert_format(
            &format!("mock.test.Resource {{\n{directives} # c\n}}"),
            &format!("mock.test.Resource {{\n  {body}  # c\n}}\n"),
        );
    }
    assert_format(
        "mock.test.Resource { name = 'a' /* 1 */ # 2\n}",
        "mock.test.Resource {\n  name = 'a'  /* 1 */  # 2\n}\n",
    );
    assert_format(
        "let policy = { statement { condition { test = 'x' } # c\n} }",
        "let policy = {\n  statement {\n    condition {\n      test = 'x'\n    }  # c\n  }\n}\n",
    );
    assert_format(
        "arguments { name: String { # interior\nvalidation {} # validation\n} # param\n}",
        "arguments {\n  name: String {  # interior\n    validation {\n    }  # validation\n  }    # param\n}\n",
    );
}

#[test]
fn issue_4527_verbatim_file() {
    let source = "arguments {\n  // why this exists\n  name: String // trailing\n  // end\n}\n";
    assert_format(
        source,
        "arguments {\n  // why this exists\n  name: String  // trailing\n  // end\n}\n",
    );
    assert_format("arguments { // keep\n}\n", "arguments {  // keep\n}\n");
}

#[test]
fn entry_head_comments_have_one_continuation_indent() {
    for (head, tail, key, formatted_head, formatted_tail, level) in [
        ("let m = {", "}", "a", "let m = {", "}\n", 1),
        (
            "mock.test.Resource {",
            "}",
            "a",
            "mock.test.Resource {",
            "}\n",
            1,
        ),
        ("attributes {", "}", "a: String", "attributes {", "}\n", 1),
        ("exports {", "}", "a: String", "exports {", "}\n", 1),
        ("arguments {", "}", "a: String", "arguments {", "}\n", 1),
        (
            "arguments { a: String {",
            "} }",
            "default",
            "arguments {\n  a: String {",
            "  }\n}\n",
            2,
        ),
        (
            "let w = wait r {",
            "}",
            "until",
            "let w = wait r {",
            "}\n",
            1,
        ),
        ("import {", "}", "id", "import {", "}\n", 1),
        ("fn f() {", "\na\n}", "let a", "fn f() {", "  a\n}\n", 1),
    ] {
        let source = format!("{head} {key} # key\n= # value\n'x' {tail}");
        let indent = "  ".repeat(level);
        let continuation = "  ".repeat(level + 1);
        let width = key.len().max(3);
        assert_format(
            &source,
            &format!(
                "{formatted_head}\n{indent}{key:width$}  # key\n{indent}{equals:width$}  # value\n{continuation}'x'\n{formatted_tail}",
                equals = "  =",
            ),
        );
    }
    assert_format(
        "let a # key\n= # value\n'x'",
        "let a  # key\n  =    # value\n  'x'\n",
    );
    assert_format(
        "attributes { a # k\n: # t\nString # type\n= # v\n{ x = 1 } }",
        "attributes {\n  a         # k\n    :       # t\n    String  # type\n    =       # v\n    {\n      x = 1\n    }\n}\n",
    );
}

#[test]
fn resource_like_blank_lines_are_kept_around_comments() {
    for (source, expected) in [
        (
            "mock.test.Resource { a = 1\n# c\n\nb = 2 }",
            "mock.test.Resource {\n  a = 1\n  # c\n\n  b = 2\n}\n",
        ),
        (
            "mock.test.Resource { a = 1\n\n# c\nb = 2 }",
            "mock.test.Resource {\n  a = 1\n\n  # c\n  b = 2\n}\n",
        ),
        (
            "mock.test.Resource { a = 1\n\n# c\n\nb = 2 }",
            "mock.test.Resource {\n  a = 1\n\n  # c\n\n  b = 2\n}\n",
        ),
    ] {
        assert_format(source, expected);
    }
    assert_format(
        "mock.test.Resource { a = 1\n# c\ntags = { x = 1 }\n# d\nb = 2 }",
        "mock.test.Resource {\n  a = 1\n\n  # c\n  tags = {\n    x = 1\n  }\n\n  # d\n  b = 2\n}\n",
    );
    assert_format(
        "mock.test.Resource { a = 1\n# c\n\ntags = { x = 1 }\n# d\n\nb = 2 }",
        "mock.test.Resource {\n  a = 1\n  # c\n\n  tags = {\n    x = 1\n  }\n  # d\n\n  b = 2\n}\n",
    );
    assert_format(
        "mock.test.Resource { a = 1\n# before\n\n# after\ntags = { x = 1 } }",
        "mock.test.Resource {\n  a = 1\n  # before\n\n  # after\n  tags = {\n    x = 1\n  }\n}\n",
    );
    assert_format(
        "mock.test.Resource { a = 1\n\nlonger = 2\nb = 3 }",
        "mock.test.Resource {\n  a = 1\n\n  longer = 2\n  b      = 3\n}\n",
    );
    assert_format(
        "mock.test.Resource { a = 1\n# c\n\nlonger = 2 }",
        "mock.test.Resource {\n  a = 1\n  # c\n\n  longer = 2\n}\n",
    );
}

#[test]
fn braces_suppress_blank_lines_even_with_inline_comments() {
    for head in [
        "mock.test.Resource",
        "attributes",
        "exports",
        "provider mock",
        "backend local",
    ] {
        for comment in ["# c", "// c", "/* c */"] {
            for inline in [true, false] {
                let before = if inline { " " } else { "\n\n" };
                let formatted_before = if inline { "  " } else { "\n  " };
                let after = if inline { "\n" } else { "\n\n" };
                assert_format(
                    &format!("{head} {{{before}{comment}\n\n\na = 1\n\n}}"),
                    &format!("{head} {{{formatted_before}{comment}{after}  a = 1\n}}\n"),
                );
            }
        }
    }
}

#[test]
fn blanks_after_a_brace_comment_start_only_after_an_own_line_comment() {
    for head in [
        "mock.test.Resource",
        "attributes",
        "exports",
        "provider mock",
        "backend local",
    ] {
        assert_format(
            &format!("{head} {{ # c1\n\n# c2\n\na = 1 }}"),
            &format!("{head} {{  # c1\n  # c2\n\n  a = 1\n}}\n"),
        );
    }
    assert_format(
        "let m = { # c1\n\n# c2\n\na = 1 }",
        "let m = {  # c1\n  # c2\n  a = 1\n}\n",
    );
    assert_format("let m = { # c1\n\na = 1 }", "let m = {  # c1\n  a = 1\n}\n");
}

#[test]
fn map_blank_lines_move_above_leading_and_tail_comments() {
    assert_format(
        "let m = {\n\n# first\na = 1\n# next\n\nb = 2\n# tail\n\n}",
        "let m = {\n  # first\n  a = 1\n\n  # next\n  b = 2\n\n  # tail\n}\n",
    );
}

#[test]
fn as_written_blank_lines_stay_on_both_sides_of_comments() {
    for head in ["attributes", "exports", "arguments"] {
        let entry = if head == "arguments" {
            "a: Int"
        } else {
            "a = 1"
        };
        let next = if head == "arguments" {
            "longer: Int"
        } else {
            "longer = 2"
        };
        assert_format(
            &format!("{head} {{\n\n# first\n\n{entry}\n\n\n# mid\n\n\n{next}\n\n# tail\n\n}}"),
            &format!("{head} {{\n  # first\n\n  {entry}\n\n  # mid\n\n  {next}\n\n  # tail\n}}\n"),
        );
    }
    assert_format(
        "arguments { a: Int\n\n\nrequire a > 0, 'positive' # c\n\n\n# d\n\n\nb: Int }",
        "arguments {\n  a: Int\n\n  require a > 0, 'positive'  # c\n\n  # d\n\n  b: Int\n}\n",
    );
}

#[test]
fn all_as_written_bodies_preserve_blank_line_positions() {
    for (head, tail, first, second) in [
        ("fn f() ", "\n", "let a = 1", "a"),
        ("for x in xs ", "\n", "let a = 1", "child {}"),
        ("if true ", "\n", "let a = 1", "a"),
        ("if true {\n  1\n} else ", "\n", "let a = 1", "a"),
        ("let w = wait r ", "\n", "until = true", "timeout = 1s"),
        ("import ", "\n", "to = mock.test.Resource 'r'", "id = 'id'"),
        (
            "moved ",
            "\n",
            "from = mock.test.Resource 'old'",
            "to = mock.test.Resource 'new'",
        ),
    ] {
        assert_format(
            &format!("{head}{{\n\n{first}\n\n\n# c\n\n\n{second}\n\n}}{tail}"),
            &format!("{head}{{\n  {first}\n\n  # c\n\n  {second}\n}}{tail}"),
        );
    }
    assert_format(
        "arguments { a: Int {\n\ndefault = 1\n\n# c\n\ndescription = 'a'\n\n} }",
        "arguments {\n  a: Int {\n    default = 1\n\n    # c\n\n    description = 'a'\n  }\n}\n",
    );
    assert_format(
        "removed {\n\n# before\n\nfrom = mock.test.Resource 'r'\n\n# after\n\n}",
        "removed {\n  # before\n\n  from = mock.test.Resource 'r'\n\n  # after\n}\n",
    );
}

#[test]
fn alignment_uses_blank_line_groups_and_simple_arguments_only() {
    assert_format(
        "arguments { a: String\nlonger: Int\n\nx: String\nwide: Int\nblock_parameter: String { default = 'x' } }",
        "arguments {\n  a     : String\n  longer: Int\n\n  x   : String\n  wide: Int\n  block_parameter: String {\n    default = 'x'\n  }\n}\n",
    );
    assert_format(
        "let w = wait r { until = true\n\ntimeout = 1s\ndepends_on = [] }",
        "let w = wait r {\n  until = true\n\n  timeout    = 1s\n  depends_on = []\n}\n",
    );
    assert_format(
        "mock.test.Resource { let x = 1\na = 2\nlonger = 3 }",
        "mock.test.Resource {\n  let x = 1\n  a      = 2\n  longer = 3\n}\n",
    );
}

#[test]
fn let_and_module_calls_have_one_indent_in_control_flow() {
    assert_format(
        "for x in xs { let a = 1 child { value = a } }\nif true { let b = 2 child { value = b } } else { let c = 3 child {} }",
        "for x in xs {\n  let a = 1\n  child {\n    value = a\n  }\n}\n\nif true {\n  let b = 2\n  child {\n    value = b\n  }\n} else {\n  let c = 3\n  child {}\n}\n",
    );
}

#[test]
fn else_gap_comments_choose_the_else_line() {
    for (gap, expected) in [
        (" /* c */ ", "} /* c */ else {"),
        (" # c\n", "}  # c\nelse {"),
        ("\n/* c */\n", "}\n/* c */\nelse {"),
        (
            " /* a */ # c\n/* b */\n",
            "}  /* a */  # c\n/* b */\nelse {",
        ),
    ] {
        assert_format(
            &format!("if true {{ 1 }}{gap}else {{ 1 }}"),
            &format!("if true {{\n  1\n{expected}\n  1\n}}\n"),
        );
    }
}

#[test]
fn block_heads_keep_opening_braces_at_the_block_indent() {
    for (head, item) in [
        ("r.a.B", "a = 1"),
        ("let r = r.a.B", "a = 1"),
        ("let r = read r.a.B", "a = 1"),
        ("provider mock", "a = 1"),
        ("let p = provider mock", "a = 1"),
        ("fn f()", "1"),
        ("for x in xs", "child {}"),
        ("if true", "1"),
        ("child", "a = 1"),
    ] {
        for comment in ["# c", "// c"] {
            assert_format(
                &format!("{head} {comment}\n{{ {item} }}"),
                &format!("{head}  {comment}\n{{\n  {item}\n}}\n"),
            );
        }
        assert_format(
            &format!("{head}\n/* c */\n{{ {item} }}"),
            &format!("{head}\n/* c */\n{{\n  {item}\n}}\n"),
        );
    }
    assert_format(
        "if true { 1 } else # c\n{ 1 }",
        "if true {\n  1\n} else  # c\n{\n  1\n}\n",
    );
    assert_format(
        "fn outer() { for x in xs # c\n{ child {} } }",
        "fn outer() {\n  for x in xs  # c\n  {\n    child {}\n  }\n}\n",
    );
}

#[test]
fn lists_use_map_comment_attachment_and_keep_source_order() {
    for (source, expected) in [
        (
            "[\n 1 // c1\n , /* c2\n more */\n]",
            "[\n  1,  // c1\n  /* c2\n more */\n]",
        ),
        ("[\n 1 # c1\n , # c2\n]", "[\n  1,  # c1\n  # c2\n]"),
        ("[1 /* c1 */, # c2\n2]", "[\n  1,  /* c1 */  # c2\n  2,\n]"),
        ("[1 # c1\n, # c2\n2]", "[\n  1,  # c1\n  # c2\n  2,\n]"),
        (
            "[1 /* c1 */, /* c2 */ # c3\n2]",
            "[\n  1,  /* c1 */  /* c2 */  # c3\n  2,\n]",
        ),
        ("[1 /* c1 */, /* c2 */2]", "[1 /* c1 */, /* c2 */ 2]"),
        (
            "[1 /* c1 */,\n# c2\n2]",
            "[\n  1,  /* c1 */\n  # c2\n  2,\n]",
        ),
        (
            "[1 # c1\n, /* c2 */2]",
            "[\n  1,  # c1\n  /* c2 */\n  2,\n]",
        ),
        ("[1 /* c1 */, # c2\n]", "[\n  1,  /* c1 */  # c2\n]"),
        ("[1\n# c1\n, # c2\n2]", "[\n  1,\n  # c1\n  # c2\n  2,\n]"),
    ] {
        let source = format!("let xs = {source}");
        assert_format(&source, &format!("let xs = {expected}\n"));
        assert_eq!(assert_conservation(&source), Some(true));
    }
}

#[test]
fn comma_only_lists_keep_comments_without_an_element() {
    for (source, expected) in [
        ("[,]", "[]"),
        ("[ , ]", "[]"),
        ("[/* c1 */, /* c2 */]", "[/* c1 */ /* c2 */]"),
        ("[ # c1\n, /* c2 */]", "[\n  # c1\n  /* c2 */\n]"),
        ("[ // c1\n, # c2\n]", "[\n  // c1\n  # c2\n]"),
        (
            "[\n/* c1\nmore */,\n/* c2 */\n]",
            "[\n  /* c1\nmore */\n  /* c2 */\n]",
        ),
    ] {
        let source = format!("let x = {source}");
        assert_format(&source, &format!("let x = {expected}\n"));
        assert_eq!(assert_conservation(&source), Some(true));
    }
}

#[test]
fn list_comment_slots_include_empty_and_last_elements() {
    for (list, expected) in [
        ("[/* c */]", "[/* c */]"),
        ("[/* c1 */ /* c2 */]", "[/* c1 */ /* c2 */]"),
        ("['a', 'b' /* c3 */]", "['a', 'b' /* c3 */]"),
        (
            "['a' /* first */, # next\n'b']",
            "[\n  'a',  /* first */  # next\n  'b',\n]",
        ),
        (
            "['a', /* first */ # next\n'b']",
            "[\n  'a',  /* first */  # next\n  'b',\n]",
        ),
        ("[\n/* c */\n]", "[\n  /* c */\n]"),
        ("[ # c\n]", "[\n  # c\n]"),
        ("['a' /* c */]", "['a' /* c */]"),
        ("['a', /* c */]", "['a' /* c */]"),
        ("['a' # c\n]", "[\n  'a',  # c\n]"),
        ("['a' /* c */, 'b']", "['a' /* c */, 'b']"),
        ("[\n'a' /* c */,\n'b'\n]", "[\n  'a',  /* c */\n  'b',\n]"),
        ("[\n'a', /* c */\n'b'\n]", "[\n  'a',  /* c */\n  'b',\n]"),
        ("['a' # c\n, 'b']", "[\n  'a',  # c\n  'b',\n]"),
        ("[\n'a', /* c */\n]", "[\n  'a',  /* c */\n]"),
        ("[ # c\n'a']", "[\n  # c\n  'a',\n]"),
    ] {
        assert_format(
            &format!("let xs = {list}"),
            &format!("let xs = {expected}\n"),
        );
    }
}

#[test]
fn depends_on_sorts_rendered_pieces_with_all_their_comments() {
    assert_sorted_format(
        "mock.test.Resource { directives { depends_on = [zebra /* inside */ [0], # zebra\napple /* apple */, mango] } }",
        "mock.test.Resource {\n  directives {\n    depends_on = [\n      apple,  /* apple */\n      mango,\n      zebra /* inside */ [0],  # zebra\n    ]\n  }\n}\n",
    );
    assert_sorted_format(
        "mock.test.Resource { directives { depends_on = [zebra[/* inside */0], /* beside */ apple] } }",
        "mock.test.Resource {\n  directives {\n    depends_on = [/* beside */ apple, zebra[ /* inside */ 0]]\n  }\n}\n",
    );
    assert_sorted_format(
        "mock.test.Resource { directives { depends_on = [zebra[ # inside\n0], # beside\napple] } }",
        "mock.test.Resource {\n  directives {\n    depends_on = [\n      apple,\n      zebra[  # inside\n        0],   # beside\n    ]\n  }\n}\n",
    );
}

#[test]
fn depends_on_sort_keeps_comments_with_each_element() {
    for names in [
        ["zebra", "apple", "mango"],
        ["apple", "mango", "zebra"],
        ["mango", "zebra", "apple"],
    ] {
        for multiline in [false, true] {
            for after_comma in [false, true] {
                for marker in ["#", "//", "/*"] {
                    let line = marker != "/*";
                    let mut source =
                        String::from("mock.test.Resource { directives { depends_on = [");
                    if multiline {
                        source.push('\n');
                    }
                    for (index, name) in names.iter().enumerate() {
                        let comment = if line {
                            format!("{marker} {name}")
                        } else {
                            format!("/* {name} */")
                        };
                        source.push_str(name);
                        if after_comma {
                            source.push(',');
                        }
                        source.push(' ');
                        source.push_str(&comment);
                        if line {
                            source.push('\n');
                        }
                        if !after_comma && (index < 2 || multiline) {
                            source.push(',');
                        }
                        if multiline || line {
                            source.push('\n');
                        } else if index < 2 {
                            source.push(' ');
                        }
                    }
                    source.push_str("] } }");
                    let mut expected =
                        String::from("mock.test.Resource {\n  directives {\n    depends_on = [");
                    let output_multiline = multiline || line;
                    if output_multiline {
                        expected.push('\n');
                    }
                    for (index, name) in ["apple", "mango", "zebra"].iter().enumerate() {
                        if output_multiline {
                            expected.push_str("      ");
                        } else if index > 0 {
                            expected.push_str(", ");
                        }
                        expected.push_str(name);
                        if output_multiline {
                            expected.push(',');
                        }
                        expected.push_str(if output_multiline { "  " } else { " " });
                        if line {
                            expected.push_str(&format!("{marker} {name}"));
                        } else {
                            expected.push_str(&format!("/* {name} */"));
                        }
                        if output_multiline {
                            expected.push('\n');
                        }
                    }
                    if output_multiline {
                        expected.push_str("    ");
                    }
                    expected.push_str("]\n  }\n}\n");
                    if after_comma && !output_multiline {
                        // The first two comments lead the following element;
                        // the final comment trails the final source element.
                        let mut owned = [
                            (names[0], names[0].to_owned()),
                            (names[1], format!("/* {} */ {}", names[0], names[1])),
                            (
                                names[2],
                                format!("/* {} */ {} /* {} */", names[1], names[2], names[2]),
                            ),
                        ];
                        owned.sort_by_key(|(name, _)| *name);
                        expected = format!(
                            "mock.test.Resource {{\n  directives {{\n    depends_on = [{}]\n  }}\n}}\n",
                            owned.map(|(_, piece)| piece).join(", "),
                        );
                    }
                    assert_sorted_format(&source, &expected);
                }
            }
        }
    }
    assert_sorted_format(
        "mock.test.Resource { directives { depends_on = [zebra, apple /* c1 */] } }",
        "mock.test.Resource {\n  directives {\n    depends_on = [apple /* c1 */, zebra]\n  }\n}\n",
    );
    assert_sorted_format(
        "mock.test.Resource { directives { depends_on = [zebra, /* apple */ apple, /* mango */ mango] } }",
        "mock.test.Resource {\n  directives {\n    depends_on = [/* apple */ apple, /* mango */ mango, zebra]\n  }\n}\n",
    );
    assert_sorted_format(
        "mock.test.Resource { directives { depends_on = [/* zebra */ zebra, apple, mango] } }",
        "mock.test.Resource {\n  directives {\n    depends_on = [apple, mango, /* zebra */ zebra]\n  }\n}\n",
    );
}

#[test]
fn quoted_resource_attribute_keys_do_not_widen_alignment() {
    assert_format(
        "mock.test.Resource { a = 1 'a.much.longer.key' = 2 longer = 3 }",
        "mock.test.Resource {\n  a      = 1\n  'a.much.longer.key' = 2\n  longer = 3\n}\n",
    );
}

#[test]
fn top_level_comments_and_statement_spacing() {
    for statement in [
        "let a = 'x'",
        "mock.test.Resource {}",
        "child {}",
        "provider mock {\n}",
        "backend local {\n}",
        "arguments {\n}",
        "attributes {\n}",
        "exports {\n}",
        "import {\n}",
        "removed {\n}",
        "moved {\n}",
        "fn f() {\n  1\n}",
        "if true {\n  1\n}",
        "for x in xs {\n  child {}\n}",
    ] {
        assert_format(&format!("{statement} # c"), &format!("{statement}  # c\n"));
    }
    assert_format(
        "for x in xs {\n  child {}\n}\n# c",
        "for x in xs {\n  child {}\n}\n# c\n",
    );
    assert_format(
        "# a\n\n# b\n\nlet a = 1\n# next\nlet b = 2",
        "# a\n# b\n\nlet a = 1\n\n# next\nlet b = 2\n",
    );
    assert_format(
        "let a = # value\n'x'\n# tail\nlet b = 'b'",
        "let a =  # value\n  'x'\n\n# tail\nlet b = 'b'\n",
    );
    assert_format(
        "let a = # value\n'x'\n# tail",
        "let a =  # value\n  'x'\n# tail\n",
    );
}

#[test]
fn control_flow_and_functions_get_the_same_statement_separator() {
    for statement in [
        "for x in xs {\n  child {}\n}",
        "if true {\n  1\n}",
        "fn f() {\n  1\n}",
    ] {
        assert_format(
            &format!("{statement}\nlet next = 1"),
            &format!("{statement}\n\nlet next = 1\n"),
        );
        assert_format(
            &format!("{statement}\n# next\nlet next = 1"),
            &format!("{statement}\n\n# next\nlet next = 1\n"),
        );
    }
}

#[test]
fn writer_indentation_uses_the_supplied_config_and_restores_after_values() {
    let source = "mock.test.Resource { a # key\n= # value\n{ b = 1 }\n# next\nx = 2 }";
    for use_tabs in [false, true] {
        let config = FormatConfig {
            indent_size: 4,
            use_tabs,
            ..Default::default()
        };
        let indent = if use_tabs { "\t" } else { "    " };
        let padding = if use_tabs { "   " } else { "      " };
        let expected = format!(
            "mock.test.Resource {{\n{indent}a{padding}# key\n{indent}{indent}=  # value\n{indent}{indent}{{\n{indent}{indent}{indent}b = 1\n{indent}{indent}}}\n\n{indent}# next\n{indent}x = 2\n}}\n"
        );
        let actual = format(source, &config).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(format(&actual, &config).unwrap(), actual);
        assert_eq!(comments(&actual), comments(source));
        assert_trailing_comment_alignment(&actual);
    }
}

#[test]
fn comment_text_including_trailing_whitespace_is_conserved() {
    assert_format(
        "# header \t\nlet a = (1 # operand \t\n+ 2) # tail \t\n",
        "# header \t\nlet a = (1  # operand \t\n  + 2)      # tail \t\n",
    );
    assert_format(
        "let xs = [1, # inline \t\n# tail \t\n]",
        "let xs = [\n  1,  # inline \t\n  # tail \t\n]\n",
    );
}

#[test]
fn nested_map_keys_do_not_start_depends_on_sorting() {
    assert_format(
        "mock.test.Resource { directives { metadata = { depends_on = [zebra, /* c */ apple] } } }",
        "mock.test.Resource {\n  directives {\n    metadata = {\n      depends_on = [zebra, /* c */ apple]\n    }\n  }\n}\n",
    );
}

#[test]
fn newline_facts_ignore_newlines_inside_block_comments() {
    for newline in ["\n", "\r\n", "\r"] {
        assert_format(
            &format!("mock.test.Resource {{ a = 1{newline}# c{newline}{newline}b = 2 }}"),
            "mock.test.Resource {\n  a = 1\n  # c\n\n  b = 2\n}\n",
        );
    }
    assert_format(
        "mock.test.Resource { a = 1 /* first\nsecond */ /* c */ b = 2 }",
        "mock.test.Resource {\n  a = 1  /* first\nsecond */  /* c */\n  b = 2\n}\n",
    );
}

struct SourceToken {
    span: Range<usize>,
    text: String,
}

fn tokens(source: &str) -> Vec<SourceToken> {
    parsed_tokens(parser::parse(source).expect("tokenized source parses"))
}

fn parsed_tokens(pairs: Pairs<'_, Rule>) -> Vec<SourceToken> {
    // Use the grammar independently of cst_builder, so dropping a real syntax
    // token while building the CST cannot hide a token-conservation failure.
    fn collect(pair: Pair<'_, Rule>, out: &mut Vec<SourceToken>) {
        if matches!(
            pair.as_rule(),
            Rule::trivia
                | Rule::ws
                | Rule::newline
                | Rule::line_comment
                | Rule::block_comment
                | Rule::EOI
        ) {
            return;
        }
        let span = pair.as_span();
        let is_string = pair.as_rule() == Rule::string;
        let mut children = pair.into_inner().peekable();
        if !is_string && children.peek().is_some() {
            for child in children {
                collect(child, out);
            }
        } else if !span.as_str().is_empty() {
            out.push(SourceToken {
                span: span.start()..span.end(),
                text: span.as_str().to_owned(),
            });
        }
    }
    let mut result = Vec::new();
    for pair in pairs {
        collect(pair, &mut result);
    }
    result
}

// Keep this corpus broad: adding a formatter grammar construct should add its
// surface form here, so its token boundaries automatically get both probes.
const CORPUS: &str = r#"backend local { path = 'state' }
provider mock { source = 'local' }
arguments {
  plain: Int
  defaulted: String = 'x'
  rich: list(map(struct { a: String, b: Int, })) {
    description = 'value'
    default = []
    validation {
      condition = !(plain < 0) && plain >= 1 || plain != 2 && plain <= 10 && plain > 0 && plain == 3
      error_message = 'bad'
    }
  }
  mode: 'dev' | 'prod' = 'dev'
  ref: mock.test.Resource
  require check(plain + 2 * 3 / 1 % 2 - 1, null) == true, 'bad'
}
attributes { typed: map(String) = {} untyped = 2 }
exports { typed: Int = 1 untyped = false }
import { to = mock.test.Resource 'new' id = 'id' }
removed { from = mock.test.Resource 'old' }
moved { from = mock.test.Resource 'old' to = mock.test.Resource 'new' }
fn f(x: Int = 1, y = 2): Int { let sum = x + y sum }
fn identity(value) { value }
let child = use { source = './child' }
let instance = child { value = 1 }
child {}
let upstream = upstream_state { source = './state' }
let configured = provider mock { region = 'local' }
let r = read mock.test.Resource { name = 'r' }
mock.test.Resource { let local = 1 name = 'r' directives { prevent_destroy = false } }
let ready = wait r { until = r.status == 'ready' timeout = 2min depends_on = [r, instance.r] }
let values = [1, 1.5, -2, 1s, true, 's', "value ${f(1, 2)}", { value = 1 }, ['nested'],]
let empty_values = [,]
let object = { 'quoted' = 1, name = {}, statement { condition { test = 'x' } } }
let computed = (f(1, 2) |> f() ?? fallback) as String
let composition = f >> f
let call = mock.fn('s')
let index = values[0].name
let nested = instance.resources['key'].value
let enum = mock.Version.2026_12_29
for x in values { let a = x mock.test.Resource {} }
for (i, x) in values { read mock.test.Resource {} }
for k, v in object { child { value = v } }
if true { let a = 1 child {} } else { mock.test.Resource {} }
let branches = if false { 1 } else { 2 }
let comprehension = for _ in values { child { value = 1 } }
let _ = 'discard'
"#;

fn token_boundaries() -> Vec<usize> {
    let mut boundaries = vec![0, CORPUS.len()];
    for token in tokens(CORPUS) {
        boundaries.extend([token.span.start, token.span.end]);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
}

fn semantic_grammar_accepts(source: &str) -> bool {
    crate::parser::parse_rule_for_test(crate::parser::Rule::file, source).is_ok()
}

fn token_sequence(pairs: Pairs<'_, Rule>) -> Vec<String> {
    parsed_tokens(pairs)
        .into_iter()
        .map(|token| token.text)
        .filter(|text| text != ",")
        .collect()
}

// Return None only when the inserted comments make the source unparseable.
// The bool records semantic-grammar admission, so callers can reject vacuity.
fn assert_conservation(source: &str) -> Option<bool> {
    let pairs = parser::parse(source).ok()?;
    let before_comments = parsed_comments(pairs.clone());
    let before_tokens = token_sequence(pairs);
    let config = FormatConfig::default();
    let output = format(source, &config).unwrap_or_else(|error| panic!("{error}\n{source}"));
    let output_pairs = parser::parse(&output).unwrap_or_else(|error| panic!("{error}\n{output}"));
    assert_trailing_comment_alignment(&output);
    assert_eq!(
        parsed_comments(output_pairs.clone()),
        before_comments,
        "ordered comments\nsource:\n{source}\noutput:\n{output}"
    );
    assert_eq!(
        token_sequence(output_pairs),
        before_tokens,
        "tokens\nsource:\n{source}\noutput:\n{output}"
    );
    assert_eq!(
        format(&output, &config).unwrap(),
        output,
        "idempotency\nsource:\n{source}"
    );
    let semantic = semantic_grammar_accepts(source);
    if semantic {
        assert!(
            semantic_grammar_accepts(&output),
            "semantic grammar rejected output\nsource:\n{source}\noutput:\n{output}"
        );
    }
    Some(semantic)
}

fn corpus_statements() -> Vec<Range<usize>> {
    parser::parse(CORPUS)
        .expect("corpus parses")
        .flat_map(Pair::into_inner)
        .filter(|pair| pair.as_rule() == Rule::statement)
        .map(|pair| {
            let span = pair.as_span();
            span.start()..span.end()
        })
        .collect()
}

#[test]
fn every_parseable_token_boundary_conserves_comments_and_tokens() {
    assert_eq!(
        assert_conservation(CORPUS),
        Some(true),
        "the base corpus must exercise both grammars"
    );
    let boundaries = token_boundaries();
    let expected: BTreeSet<_> = boundaries.iter().copied().collect();
    let statements = corpus_statements();
    assert!(!statements.is_empty());
    let mut visited: [BTreeSet<usize>; 2] = std::array::from_fn(|_| BTreeSet::new());
    let mut accepted: [BTreeSet<usize>; 2] = std::array::from_fn(|_| BTreeSet::new());
    let mut semantic: [BTreeSet<usize>; 2] = std::array::from_fn(|_| BTreeSet::new());
    {
        let mut probe = |context: &Range<usize>, boundary: usize| {
            assert!(context.start <= boundary && boundary <= context.end);
            for (style, comment) in [format!(" /* c{boundary} */ "), format!(" # c{boundary}\n")]
                .into_iter()
                .enumerate()
            {
                visited[style].insert(boundary);
                let source = format!(
                    "{}{}{}",
                    &CORPUS[context.start..boundary],
                    comment,
                    &CORPUS[boundary..context.end]
                );
                if let Some(main_accepts) = assert_conservation(&source) {
                    accepted[style].insert(boundary);
                    if main_accepts {
                        semantic[style].insert(boundary);
                    }
                }
            }
        };
        // Every statement keeps its original global offsets. Only the first
        // and last include outer trivia, covering both full-file boundaries.
        for (index, statement) in statements.iter().enumerate() {
            let start = if index == 0 { 0 } else { statement.start };
            let end = if index + 1 == statements.len() {
                CORPUS.len()
            } else {
                statement.end
            };
            let context = start..end;
            for boundary in boundaries
                .iter()
                .copied()
                .filter(|b| context.start <= *b && *b <= context.end)
            {
                probe(&context, boundary);
            }
        }
        // Probe both ends of each inter-statement gap in the adjacent pair:
        // trailing comments on the first and leading comments on the second.
        for pair in statements.windows(2) {
            let context = pair[0].start..pair[1].end;
            for boundary in [pair[0].end, pair[1].start] {
                probe(&context, boundary);
            }
        }
    }
    for (style, seen) in visited.iter().enumerate() {
        assert!(
            expected.is_subset(seen),
            "comment style {style} missed boundaries: {:?}",
            expected.difference(seen).collect::<Vec<_>>()
        );
        assert!(
            accepted[style].len() > 200,
            "comment style {style} must exercise parseable insertions at distinct boundaries"
        );
        assert!(
            semantic[style].len() > 200,
            "comment style {style} must exercise the semantic grammar at distinct boundaries"
        );
    }
}

fn inserted_comment(kind: usize, id: &str) -> String {
    match kind {
        0 => format!("# {id}"),
        1 => format!("// {id}"),
        2 => format!("/* {id} */"),
        3 => format!("/* {id}\ncontinued */"),
        _ => unreachable!(),
    }
}

#[test]
fn paired_comments_at_every_comma_brace_and_bracket_conserve_syntax() {
    let punctuation: Vec<_> = tokens(CORPUS)
        .into_iter()
        .filter(|token| matches!(token.text.as_str(), "," | "{" | "}" | "[" | "]"))
        .collect();
    let mut visited = BTreeSet::new();
    let mut accepted = 0;
    let mut semantic = 0;
    for statement in corpus_statements() {
        for token in punctuation
            .iter()
            .filter(|token| statement.start <= token.span.start && token.span.end <= statement.end)
        {
            for before in 0..4 {
                for after in 0..4 {
                    visited.insert((token.span.start, before, after));
                    let insert = |kind, id: &str| {
                        let marker = inserted_comment(kind, id);
                        if kind < 2 {
                            format!(" {marker}\n")
                        } else {
                            format!(" {marker} ")
                        }
                    };
                    // Terminate line comments, while block comments may stay
                    // beside the token or the other comment in the same gap.
                    let source = format!(
                        "{}{}{}{}{}",
                        &CORPUS[statement.start..token.span.start],
                        insert(before, "before"),
                        token.text,
                        insert(after, "after"),
                        &CORPUS[token.span.end..statement.end],
                    );
                    if let Some(main_accepts) = assert_conservation(&source) {
                        accepted += 1;
                        semantic += usize::from(main_accepts);
                    }
                }
            }
        }
    }
    assert_eq!(visited.len(), punctuation.len() * 16);
    assert!(accepted > punctuation.len() * 8, "parseable paired probes");
    assert!(semantic > punctuation.len() * 8, "semantic paired probes");
}

#[test]
fn random_comment_combinations_conserve_order_tokens_and_semantic_syntax() {
    // No extra dependency: a fixed seed keeps the cases reproducible.
    // Sorting directives.depends_on is covered separately, outside CORPUS.
    fn next(state: &mut u64) -> usize {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state as usize
    }
    assert_eq!(assert_conservation(CORPUS), Some(true));
    let boundaries = token_boundaries();
    let mut state = 0x9e37_79b9_7f4a_7c15;
    let mut accepted = 0;
    let mut semantic = 0;
    const CASES: usize = 192;
    for case in 0..CASES {
        let count = 1 + next(&mut state) % 6;
        let mut insertions = Vec::with_capacity(count);
        for comment in 0..count {
            let boundary = boundaries[next(&mut state) % boundaries.len()];
            let kind = next(&mut state) % 4;
            let before = next(&mut state) % 3;
            let after = next(&mut state) % 3;
            let marker = inserted_comment(kind, &format!("c{case}_{comment}"));
            insertions.push((
                boundary,
                format!("{} {marker}{}", "\n".repeat(before), "\n".repeat(after)),
            ));
        }
        insertions.sort_by_key(|(boundary, _)| *boundary);
        let mut source = String::new();
        let mut cursor = 0;
        for (boundary, insertion) in insertions {
            source.push_str(&CORPUS[cursor..boundary]);
            source.push_str(&insertion);
            cursor = boundary;
        }
        source.push_str(&CORPUS[cursor..]);
        if let Some(main_accepts) = assert_conservation(&source) {
            accepted += 1;
            semantic += usize::from(main_accepts);
        }
    }
    assert!(
        accepted > CASES / 2 && semantic > CASES / 2,
        "a majority of random cases must exercise both grammars: formatter={accepted}, semantic={semantic}, cases={CASES}"
    );
}
