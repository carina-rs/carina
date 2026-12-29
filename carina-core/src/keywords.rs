//! Single source of truth for the Carina DSL's reserved keywords.
//!
//! The LSP (semantic tokens, completion) and the TextMate grammars each
//! maintain their own representation; parity tests keep them from drifting
//! apart.

/// Semantic role of a keyword, aligned with the TextMate scope split used by
/// `editors/vscode/syntaxes/carina.tmLanguage.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeywordKind {
    /// Binding / function introducer: `let`, `fn`.
    Storage,
    /// Top-level / structural block declarations: `provider`, `backend`,
    /// `upstream_state`, `exports`, `attributes`, `arguments`, `validation`,
    /// `moved`, `removed`.
    Declaration,
    /// Control flow and checked conversion: `for`, `in`, `if`, `else`, `as`.
    Control,
    /// Prefix / non-block keywords: `use`, `import`, `require`, `read`.
    Other,
    /// Null literal.
    NullLiteral,
}

pub const KEYWORDS: &[(&str, KeywordKind)] = &[
    ("fn", KeywordKind::Storage),
    ("let", KeywordKind::Storage),
    ("wait", KeywordKind::Storage),
    ("arguments", KeywordKind::Declaration),
    ("attributes", KeywordKind::Declaration),
    ("backend", KeywordKind::Declaration),
    ("exports", KeywordKind::Declaration),
    ("moved", KeywordKind::Declaration),
    ("provider", KeywordKind::Declaration),
    ("removed", KeywordKind::Declaration),
    ("upstream_state", KeywordKind::Declaration),
    ("validation", KeywordKind::Declaration),
    ("as", KeywordKind::Control),
    ("else", KeywordKind::Control),
    ("for", KeywordKind::Control),
    ("if", KeywordKind::Control),
    ("in", KeywordKind::Control),
    ("depends_on", KeywordKind::Other),
    ("ignore_changes", KeywordKind::Other),
    ("import", KeywordKind::Other),
    ("read", KeywordKind::Other),
    ("require", KeywordKind::Other),
    ("until", KeywordKind::Other),
    ("use", KeywordKind::Other),
    ("null", KeywordKind::NullLiteral),
];

/// Keywords filtered by kind.
pub fn by_kind(kind: KeywordKind) -> impl Iterator<Item = &'static str> {
    KEYWORDS
        .iter()
        .filter(move |(_, k)| *k == kind)
        .map(|(name, _)| *name)
}

/// Return true when `word` is a reserved keyword.
pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.iter().any(|(name, _)| *name == word)
}

/// A reserved spelling selected from the static keyword and boolean inventory.
/// Diagnostics cannot retain arbitrary source text as a rejected name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservedName(&'static str);

impl ReservedName {
    pub(crate) fn from_grammar(spelling: &str) -> Self {
        Self(
            KEYWORDS
                .iter()
                .map(|(name, _)| *name)
                .chain(["true", "false"])
                .find(|name| *name == spelling)
                .expect("reserved_name grammar matches the reserved inventory"),
        )
    }

    pub(crate) fn name_error_message(self) -> String {
        format!("`{}` is a keyword and cannot be used as a name", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_are_unique() {
        let mut names: Vec<&str> = KEYWORDS.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(
            names.len(),
            unique.len(),
            "Duplicate keyword entry in KEYWORDS"
        );
    }

    #[test]
    fn pest_grammar_contains_every_keyword() {
        let pest_grammar = concat!(
            include_str!("parser/carina.pest"),
            include_str!("parser/lexical.pest")
        );
        for (name, _) in KEYWORDS {
            let literal = format!("\"{}\"", name);
            assert!(
                pest_grammar.contains(&literal),
                "KEYWORDS entry `{}` is not referenced as a string literal in carina.pest. \
                 Either the pest grammar lost a keyword or KEYWORDS has a stale entry.",
                name
            );
        }
    }

    #[test]
    fn reserved_names_match_keywords_and_booleans() {
        let grammar = include_str!("parser/names.pest");
        let body = grammar
            .split_once("reserved_word = _{")
            .expect("silent reserved_word rule")
            .1
            .split_once('}')
            .expect("reserved_word body")
            .0;
        let literals: Vec<_> = body.split('"').skip(1).step_by(2).collect();
        let actual: std::collections::BTreeSet<_> = literals.iter().copied().collect();
        let expected: std::collections::BTreeSet<_> = KEYWORDS
            .iter()
            .map(|(name, _)| *name)
            .chain(["true", "false"])
            .collect();
        assert_eq!(literals.len(), actual.len(), "duplicate reserved literal");
        assert_eq!(
            actual, expected,
            "reserved grammar and keyword inventory drifted"
        );
        for (index, &literal) in literals.iter().enumerate() {
            for later in &literals[index + 1..] {
                assert!(
                    !later.starts_with(literal),
                    "reserved literal `{literal}` is a prefix of later literal `{later}`"
                );
            }
        }
        let name_body = grammar
            .split_once("reserved_name = @{")
            .expect("visible atomic reserved_name rule")
            .1
            .split_once('}')
            .expect("reserved_name body")
            .0;
        assert_eq!(name_body.trim(), "reserved_word ~ !identifier_continue");
    }

    #[test]
    fn is_keyword_matches_list() {
        assert!(is_keyword("let"));
        assert!(is_keyword("upstream_state"));
        assert!(!is_keyword("not_a_keyword"));
        assert!(!is_keyword(""));
    }

    #[test]
    fn depends_on_is_a_keyword() {
        assert!(is_keyword("depends_on"));
    }

    #[test]
    fn ignore_changes_is_a_keyword() {
        assert!(is_keyword("ignore_changes"));
    }

    #[test]
    fn by_kind_partitions_correctly() {
        let storage: Vec<&str> = by_kind(KeywordKind::Storage).collect();
        assert_eq!(storage, vec!["fn", "let", "wait"]);
        let null: Vec<&str> = by_kind(KeywordKind::NullLiteral).collect();
        assert_eq!(null, vec!["null"]);
    }

    #[test]
    fn wait_is_a_storage_keyword() {
        assert!(is_keyword("wait"));
        let storage: Vec<&str> = by_kind(KeywordKind::Storage).collect();
        assert!(storage.contains(&"wait"));
    }

    #[test]
    fn until_is_an_other_keyword() {
        assert!(is_keyword("until"));
        let other: Vec<&str> = by_kind(KeywordKind::Other).collect();
        assert!(other.contains(&"until"));
    }
}
