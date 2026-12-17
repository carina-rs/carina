//! Failed-file text is admitted once. Protected failures retain no authored text.
use super::{ParseWarningSpan, Rule};
use crate::parser::ParseErrorLeaf;

/// A public failed file can only be minted by `failed_file_text`.
///
/// ```compile_fail
/// use carina_core::parser::PublicFailedFileText;
/// let _ = PublicFailedFileText("secret('private')");
/// ```
#[derive(Clone, Copy)]
pub struct PublicFailedFileText<'a>(&'a str);
impl<'a> PublicFailedFileText<'a> {
    pub fn text(self) -> &'a str {
        self.0
    }
}

/// The protected arm has no source to accidentally excerpt or lint.
#[derive(Clone, Copy)]
pub enum FailedFileText<'a> {
    Public(PublicFailedFileText<'a>),
    Protected,
}

/// The one failed-file decision. The canonical identifier continuation set is
/// ASCII_ALPHANUMERIC | "_". There is deliberately no left-boundary test.
pub fn failed_file_text(source: &str) -> FailedFileText<'_> {
    let bytes = source.as_bytes();
    if bytes.windows(6).enumerate().any(|(start, word)| {
        word == b"secret"
            && bytes
                .get(start + 6)
                .is_none_or(|next| !next.is_ascii_alphanumeric() && *next != b'_')
    }) {
        FailedFileText::Protected
    } else {
        FailedFileText::Public(PublicFailedFileText(source))
    }
}

impl std::fmt::Debug for FailedFileText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Public(_) => "PublicFailedFileText { .. }",
            Self::Protected => "ProtectedFailedFile",
        })
    }
}

#[derive(Debug, Clone)]
pub enum ParseFailureKind {
    Syntax,
    UnterminatedHeredoc,
    InvalidExpression,
    ProviderFunction(super::ProviderFunctionFailure),
    SecretPositions(crate::validation::secret_uses::SecretUseReport),
    ProviderArguments(crate::validation::secret_uses::SecretUseReport),
}
/// Protected failures retain only a static kind, parser coordinates, or fixed
/// position findings. They never retain source or payload text.
#[derive(Debug, Clone)]
pub struct ProtectedParseFailure {
    kind: ParseFailureKind,
    range: ParseWarningSpan,
}
impl ProtectedParseFailure {
    pub(super) fn provider_function(
        error: super::ProviderFunctionFailure,
        range: ParseWarningSpan,
    ) -> Self {
        Self {
            kind: ParseFailureKind::ProviderFunction(error),
            range,
        }
    }

    pub(super) fn with_provider_function(self, error: super::ProviderFunctionFailure) -> Self {
        Self::provider_function(error, self.range)
    }

    pub(crate) fn provider_function_error(&self) -> Option<super::ProviderFunctionFailure> {
        match self.kind() {
            ParseFailureKind::ProviderFunction(error) => Some(error.clone()),
            ParseFailureKind::Syntax
            | ParseFailureKind::UnterminatedHeredoc
            | ParseFailureKind::InvalidExpression
            | ParseFailureKind::SecretPositions(_)
            | ParseFailureKind::ProviderArguments(_) => None,
        }
    }

    pub(crate) fn secret_positions(
        report: crate::validation::secret_uses::SecretUseReport,
    ) -> Self {
        let span = report
            .findings()
            .first()
            .expect("a rejected intrinsic has authored position findings")
            .location()
            .span();
        Self {
            kind: ParseFailureKind::SecretPositions(report),
            range: ParseWarningSpan {
                start_line: span.start_line(),
                start_column: span.start_column(),
                end_line: span.end_line(),
                end_column: span.end_column(),
            },
        }
    }

    pub(crate) fn provider_arguments(
        report: crate::validation::secret_uses::SecretUseReport,
    ) -> Self {
        let mut failure = Self::secret_positions(report.clone());
        failure.kind = ParseFailureKind::ProviderArguments(report);
        failure
    }

    pub(super) fn expression(start: (usize, usize), end: (usize, usize)) -> Self {
        Self {
            kind: ParseFailureKind::InvalidExpression,
            range: ParseWarningSpan {
                start_line: start.0,
                start_column: start.1,
                end_line: end.0,
                end_column: end.1,
            },
        }
    }
    pub(super) fn syntax(error: &pest::error::Error<Rule>) -> Self {
        let (start, end) = match error.line_col {
            pest::error::LineColLocation::Pos(position) => (position, position),
            pest::error::LineColLocation::Span(start, end) => (start, end),
        };
        Self {
            kind: ParseFailureKind::Syntax,
            range: ParseWarningSpan {
                start_line: start.0,
                start_column: start.1,
                end_line: end.0,
                end_column: end.1,
            },
        }
    }
    pub(crate) fn heredoc(line: usize, column: usize) -> Self {
        Self {
            kind: ParseFailureKind::UnterminatedHeredoc,
            range: ParseWarningSpan {
                start_line: line,
                start_column: column,
                end_line: line,
                end_column: column,
            },
        }
    }
    pub fn range(&self) -> &ParseWarningSpan {
        &self.range
    }
    pub fn kind(&self) -> &ParseFailureKind {
        &self.kind
    }
    pub fn secret_position_report(
        &self,
    ) -> Option<&crate::validation::secret_uses::SecretUseReport> {
        match &self.kind {
            ParseFailureKind::SecretPositions(report)
            | ParseFailureKind::ProviderArguments(report) => Some(report),
            ParseFailureKind::Syntax
            | ParseFailureKind::ProviderFunction(_)
            | ParseFailureKind::UnterminatedHeredoc
            | ParseFailureKind::InvalidExpression => None,
        }
    }
}
impl std::fmt::Display for ProtectedParseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match &self.kind {
            ParseFailureKind::SecretPositions(_) | ParseFailureKind::ProviderArguments(_) => {
                let error =
                    super::ParseError::Leaf(ParseErrorLeaf::ProtectedFile(Box::new(self.clone())));
                for (index, diagnostic) in error
                    .diagnostics(None, super::ParseDiagnosticStyle::Machine)
                    .iter()
                    .enumerate()
                {
                    if index > 0 {
                        writeln!(f)?;
                    }
                    write!(f, "{diagnostic}")?;
                }
                return Ok(());
            }
            ParseFailureKind::Syntax => "Syntax error",
            ParseFailureKind::ProviderFunction(error) => return std::fmt::Display::fmt(error, f),
            ParseFailureKind::UnterminatedHeredoc => "Unterminated heredoc",
            ParseFailureKind::InvalidExpression => "Invalid expression",
        };
        write!(
            f,
            "{label} at line {}, column {}",
            self.range.start_line, self.range.start_column
        )
    }
}
impl std::error::Error for ProtectedParseFailure {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn protected_provider_function_failure_retains_only_the_reason_and_coordinates() {
        use std::error::Error;
        {
            let error = super::super::ProviderFunctionFailure::from(
                crate::provider::HostError::internal("provider function failed"),
            );
            let message = error.to_string();
            let range = ParseWarningSpan {
                start_line: 3,
                start_column: 5,
                end_line: 3,
                end_column: 29,
            };
            let failure = ProtectedParseFailure::provider_function(error.clone(), range.clone());
            assert_eq!(failure.provider_function_error(), Some(error));
            assert_eq!(failure.to_string(), message);
            assert_eq!(failure.range(), &range);
            assert!(failure.secret_position_report().is_none());
            assert!(failure.source().is_none());
            assert!(!format!("{failure:?}").contains("CANARY"));
        }
    }
    #[test]
    fn failed_file_decision_has_only_the_canonical_right_boundary() {
        for source in [
            "secret",
            "requiresecret(",
            "ifsecret(",
            "insecret(",
            "mysecret(",
            "secret (",
            "secret/*c*/(",
            "# secret rotation",
            "secreté",
            "0secret",
            "'secret'",
            "secret\n",
        ] {
            assert!(
                matches!(failed_file_text(source), FailedFileText::Protected),
                "{source}"
            );
        }
        for source in [
            "secret_name",
            "secretsmanager",
            "Secret",
            "secret0",
            "secretA",
            "nosecrets",
            "",
        ] {
            assert!(
                matches!(failed_file_text(source), FailedFileText::Public(_)),
                "{source}"
            );
        }
    }
}
