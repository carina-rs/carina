//! The diagnostic projection shared by parser consumers.

use std::path::{Path, PathBuf};

use super::{DeclarationLocation, ParseError, ParseErrorLeaf, ParseFailureKind, ParseWarningSpan};
use crate::validation::secret_uses::SecretUseFinding;

/// Public syntax errors retain the editor's source excerpt. Machine reports
/// omit it; protected failures never retain an excerpt in either presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseDiagnosticStyle<'a> {
    Machine,
    Editor,
    /// Buffer-only parsing historically uses the leaf parser's range rather
    /// than an enclosing semantic element, and locates protected syntax text.
    EditorBuffer,
    /// Preserve the complete public error text in an analysis context.
    Display,
    /// Preserve resolver error chains and optionally make their paths relative.
    ErrorChain {
        relative_to: Option<&'a Path>,
    },
}

impl ParseDiagnosticStyle<'_> {
    fn contextual(self) -> bool {
        match self {
            Self::Display | Self::ErrorChain { .. } => true,
            Self::Machine | Self::Editor | Self::EditorBuffer => false,
        }
    }

    fn display_path(self, path: &Path) -> std::path::Display<'_> {
        match self {
            Self::ErrorChain {
                relative_to: Some(root),
            } => path.strip_prefix(root).unwrap_or(path).display(),
            Self::Machine
            | Self::Editor
            | Self::EditorBuffer
            | Self::Display
            | Self::ErrorChain { relative_to: None } => path.display(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseDiagnosticLocation {
    Authored(DeclarationLocation),
    Source {
        file: Option<PathBuf>,
        range: Option<ParseWarningSpan>,
    },
}

impl ParseDiagnosticLocation {
    pub fn file(&self) -> Option<&Path> {
        match self {
            Self::Authored(location) => Some(location.file().path()),
            Self::Source { file, .. } => file.as_deref(),
        }
    }

    pub fn range(&self) -> Option<ParseWarningSpan> {
        match self {
            Self::Authored(location) => {
                let span = location.span();
                Some(ParseWarningSpan {
                    start_line: span.start_line(),
                    start_column: span.start_column(),
                    end_line: span.end_line(),
                    end_column: span.end_column(),
                })
            }
            Self::Source { range, .. } => range.clone(),
        }
    }
}

/// Findings own their immutable reason and authored location. Only parser
/// diagnostics may acquire an enclosing context or a fallback source range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseDiagnostic {
    Finding(SecretUseFinding),
    ProviderSecret(crate::validation::provider_secrets::ProviderSecretFinding),
    Parser(ParserDiagnostic),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParserDiagnostic {
    message: String,
    location: ParseDiagnosticLocation,
}

impl ParserDiagnostic {
    pub fn new(message: String, location: ParseDiagnosticLocation) -> Self {
        Self { message, location }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn location(&self) -> &ParseDiagnosticLocation {
        &self.location
    }

    pub fn set_location(&mut self, location: ParseDiagnosticLocation) {
        self.location = location;
    }

    pub fn set_source_file(&mut self, path: &Path) {
        if let ParseDiagnosticLocation::Source { file, .. } = &mut self.location {
            *file = Some(path.to_path_buf());
        }
    }

    pub fn set_source_range(&mut self, source_range: Option<ParseWarningSpan>) {
        if let ParseDiagnosticLocation::Source { range, .. } = &mut self.location {
            *range = source_range;
        }
    }

    pub fn map_message(&mut self, map: impl FnOnce(&str) -> String) {
        self.message = map(&self.message);
    }

    pub fn into_parts(self) -> (String, ParseDiagnosticLocation) {
        (self.message, self.location)
    }
}

impl ParseDiagnostic {
    pub fn message(&self) -> &str {
        match self {
            Self::Finding(finding) => finding.message(),
            Self::ProviderSecret(finding) => finding.message(),
            Self::Parser(parser) => parser.message(),
        }
    }

    pub fn file(&self) -> Option<&Path> {
        match self {
            Self::Finding(finding) => Some(finding.location().file().path()),
            Self::ProviderSecret(finding) => Some(finding.location().file().path()),
            Self::Parser(parser) => parser.location().file(),
        }
    }

    pub fn range(&self) -> Option<ParseWarningSpan> {
        match self {
            Self::Finding(finding) => {
                ParseDiagnosticLocation::Authored(finding.location().clone()).range()
            }
            Self::ProviderSecret(finding) => {
                ParseDiagnosticLocation::Authored(finding.location().clone()).range()
            }
            Self::Parser(parser) => parser.location().range(),
        }
    }
}

impl std::fmt::Display for ParseDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(file) = self.file() {
            write!(f, "{}", file.display())?;
            if let Some(range) = self.range() {
                write!(f, ":{}:{}", range.start_line, range.start_column)?;
            }
            f.write_str(": ")?;
        }
        match self {
            Self::Finding(finding) => write!(f, "[{}] {}", finding.code(), finding.message()),
            Self::ProviderSecret(finding) => {
                write!(f, "[{}] {}", finding.code(), finding.message())
            }
            Self::Parser(parser) => f.write_str(parser.message()),
        }
    }
}

impl ParseError {
    /// Omit outer text context for position findings and fixed provider-function failures.
    /// Empty sets and non-parse diagnostics still need their enclosing context.
    pub fn omit_display_context<'a>(errors: impl IntoIterator<Item = Option<&'a Self>>) -> bool {
        let mut errors = errors.into_iter().peekable();
        errors.peek().is_some()
            && errors.all(|error| {
                error.is_some_and(|error| {
                    error.is_secret_position_failure() || error.provider_function_error().is_some()
                })
            })
    }

    pub(crate) fn display_in_file<'a>(&'a self, file: &'a Path) -> impl std::fmt::Display + 'a {
        ParseErrorInFile { error: self, file }
    }

    /// The only parse-error-to-diagnostics conversion. Every finding keeps its
    /// own code and authored location, including through file/element wrappers.
    pub fn diagnostics(
        &self,
        file: Option<&Path>,
        style: ParseDiagnosticStyle<'_>,
    ) -> Vec<ParseDiagnostic> {
        let contextual = style.contextual() && self.provider_function_error().is_none();
        let leaf = match self.layer() {
            super::ParseErrorLayer::Located { path, inner } => {
                let mut diagnostics = inner.diagnostics(Some(path), style);
                for diagnostic in &mut diagnostics {
                    match diagnostic {
                        ParseDiagnostic::Finding(_) | ParseDiagnostic::ProviderSecret(_) => {}
                        ParseDiagnostic::Parser(parser) => {
                            if contextual {
                                parser.map_message(|message| {
                                    format!("{}: {message}", style.display_path(path))
                                });
                            }
                        }
                    }
                }
                return diagnostics;
            }
            super::ParseErrorLayer::AtElement { finding, inner } => {
                let mut diagnostics = inner.diagnostics(file, style);
                for diagnostic in &mut diagnostics {
                    match diagnostic {
                        ParseDiagnostic::Finding(_) | ParseDiagnostic::ProviderSecret(_) => {}
                        ParseDiagnostic::Parser(parser) => match style {
                            ParseDiagnosticStyle::EditorBuffer => {
                                parser.set_source_file(finding.location().file().path());
                            }
                            ParseDiagnosticStyle::Machine
                            | ParseDiagnosticStyle::Editor
                            | ParseDiagnosticStyle::Display
                            | ParseDiagnosticStyle::ErrorChain { .. } => {
                                if contextual {
                                    let location = finding.location();
                                    let span = location.span();
                                    parser.map_message(|message| {
                                        format!(
                                            "{}:{}:{}: {message}",
                                            style.display_path(location.file().path()),
                                            span.start_line(),
                                            span.start_column(),
                                        )
                                    });
                                }
                                parser.set_location(ParseDiagnosticLocation::Authored(
                                    finding.location().clone(),
                                ));
                            }
                        },
                    }
                }
                return diagnostics;
            }
            super::ParseErrorLayer::DeferredForBodyTemplate {
                line,
                header,
                inner,
                ..
            } => {
                if self.provider_function_error().is_some() {
                    return inner.diagnostics(file, style);
                }
                // This wrapper historically embeds its cause's Display text,
                // including absolute paths, without exposing its source chain.
                let mut diagnostics = inner.diagnostics(file, ParseDiagnosticStyle::Display);
                for diagnostic in &mut diagnostics {
                    match diagnostic {
                        ParseDiagnostic::Finding(_) | ParseDiagnostic::ProviderSecret(_) => {}
                        ParseDiagnostic::Parser(parser) => {
                            parser.map_message(|message| format!(
                                "Deferred `for` expression `{header}` at line {line} cannot build its body template because its loop value is not known at plan time: {message}"
                            ));
                            parser.set_location(ParseDiagnosticLocation::Source {
                                file: file.map(Path::to_path_buf),
                                range: self.diagnostic_range(),
                            });
                        }
                    }
                }
                return diagnostics;
            }
            super::ParseErrorLayer::Leaf(leaf) => leaf,
        };
        let message = match leaf {
            ParseErrorLeaf::ProviderSecret(finding) => {
                return vec![ParseDiagnostic::ProviderSecret((**finding).clone())];
            }
            ParseErrorLeaf::ProtectedFile(failure) => match failure.kind() {
                ParseFailureKind::SecretPositions(report)
                | ParseFailureKind::ProviderArguments(report) => {
                    return report
                        .findings()
                        .iter()
                        .cloned()
                        .map(ParseDiagnostic::Finding)
                        .collect();
                }
                ParseFailureKind::Syntax | ParseFailureKind::UnterminatedHeredoc
                    if style == ParseDiagnosticStyle::EditorBuffer =>
                {
                    failure.to_string()
                }
                ParseFailureKind::Syntax => "Syntax error".to_string(),
                ParseFailureKind::UnterminatedHeredoc => "Unterminated heredoc".to_string(),
                ParseFailureKind::InvalidExpression => "Invalid expression".to_string(),
                ParseFailureKind::ProviderFunction(error) => error.to_string(),
            },
            ParseErrorLeaf::Syntax(error) => match style {
                ParseDiagnosticStyle::Machine => {
                    format!("Syntax error: {}", error.variant.message())
                }
                ParseDiagnosticStyle::Editor
                | ParseDiagnosticStyle::EditorBuffer
                | ParseDiagnosticStyle::Display
                | ParseDiagnosticStyle::ErrorChain { .. } => error.to_string(),
            },
            ParseErrorLeaf::KeywordAsName { keyword, .. } => keyword.name_error_message(),
            ParseErrorLeaf::RequireOutsideArguments { .. } => {
                super::error::REQUIRE_OUTSIDE_ARGUMENTS_MESSAGE.to_string()
            }
            ParseErrorLeaf::InsideSecret { .. } => {
                crate::resource::INSIDE_SECRET_MESSAGE.to_string()
            }
            ParseErrorLeaf::ProviderFunction { error, .. } => error.to_string(),
            ParseErrorLeaf::InterpolationInConstraintString { kind, .. } => {
                format!("interpolation is not supported in a {kind}")
            }
            ParseErrorLeaf::InvalidAuthoredExpression { diagnostic, .. } => diagnostic.to_string(),
            ParseErrorLeaf::InvalidExpression { message, .. }
            | ParseErrorLeaf::IntegerArithmetic { message, .. }
            | ParseErrorLeaf::UnresolvedDeclarationType { message, .. } => message.clone(),
            ParseErrorLeaf::Evaluation { error, .. } => error.to_string(),
            ParseErrorLeaf::InvalidFloatLiteral { source, .. } => format!(
                "Invalid float literal: {}",
                crate::executor::render_error_chain(source)
            ),
            ParseErrorLeaf::UnknownFunction { name, .. } => format!("Unknown function '{name}'"),
            ParseErrorLeaf::ReservedResourceAttribute { attribute, .. } => format!(
                "Reserved attribute name '{attribute}': names starting with '_' are reserved for Carina"
            ),
            ParseErrorLeaf::InterpolationNotAllowedInLiteralString { .. } => {
                "interpolation is not allowed in this string literal".to_string()
            }
            ParseErrorLeaf::InvalidResourceIdentity { error, .. } => error.to_string(),
            ParseErrorLeaf::DuplicateBinding { name, .. } => format!("Duplicate binding: {name}"),
            ParseErrorLeaf::UserFunctionError(message) => message.clone(),
            ParseErrorLeaf::RetainedEvidence(error) => error.to_string(),
            ParseErrorLeaf::SecretInConstraint { .. }
            | ParseErrorLeaf::UnavailableSecret(_)
            | ParseErrorLeaf::ValueWalk(_)
            | ParseErrorLeaf::ForKey(_)
            | ParseErrorLeaf::ValueKeyedSubscript { .. }
            | ParseErrorLeaf::ForIterableShape { .. }
            | ParseErrorLeaf::UnboundLoopRead { .. }
            | ParseErrorLeaf::DeferredForBodyUnsupported(_)
            | ParseErrorLeaf::BackendValueNotKnown(_)
            | ParseErrorLeaf::SecretDerivedBackendAttribute { .. }
            | ParseErrorLeaf::InvalidResourceType(_)
            | ParseErrorLeaf::UndefinedIdentifier { .. }
            | ParseErrorLeaf::UndefinedDeferredIterable { .. }
            | ParseErrorLeaf::InternalError { .. }
            | ParseErrorLeaf::RecursiveFunction(_)
            | ParseErrorLeaf::CyclicLetBinding { .. } => crate::executor::render_error_chain(self),
        };
        let message = match style {
            ParseDiagnosticStyle::Display => self.to_string(),
            ParseDiagnosticStyle::ErrorChain { .. } => crate::executor::render_error_chain(self),
            ParseDiagnosticStyle::Machine
            | ParseDiagnosticStyle::Editor
            | ParseDiagnosticStyle::EditorBuffer => message,
        };
        let mut range = self.diagnostic_range();
        if style != ParseDiagnosticStyle::Machine {
            // Preserve the editor's historical range for a public pest error
            // and for failures whose parser only retained a line number.
            match leaf {
                ParseErrorLeaf::Syntax(_) => {
                    if let Some(range) = &mut range {
                        range.end_line = range.start_line;
                        range.end_column = range.start_column + 1;
                    }
                }
                ParseErrorLeaf::InsideSecret { line }
                | ParseErrorLeaf::ProviderFunction { line, .. }
                | ParseErrorLeaf::SecretInConstraint { line }
                | ParseErrorLeaf::InvalidExpression { line, .. }
                | ParseErrorLeaf::InvalidAuthoredExpression { line, .. }
                | ParseErrorLeaf::Evaluation { line, .. }
                | ParseErrorLeaf::InvalidFloatLiteral { line, .. }
                | ParseErrorLeaf::UnboundLoopRead {
                    line, span: None, ..
                }
                | ParseErrorLeaf::InterpolationNotAllowedInLiteralString { line }
                | ParseErrorLeaf::InvalidResourceIdentity { line, .. } => {
                    if range.is_none() {
                        range = Some(ParseWarningSpan {
                            start_line: *line,
                            start_column: 1,
                            end_line: *line,
                            end_column: 101,
                        });
                    }
                }
                ParseErrorLeaf::DuplicateBinding { line, .. }
                | ParseErrorLeaf::UndefinedIdentifier {
                    line, span: None, ..
                } => {
                    if range.is_none() {
                        range = Some(ParseWarningSpan {
                            start_line: *line,
                            start_column: 1,
                            end_line: *line,
                            end_column: 1,
                        });
                    }
                }
                // These leaves already retain their range or have none.
                ParseErrorLeaf::ProviderSecret(_)
                | ParseErrorLeaf::RetainedEvidence(_)
                | ParseErrorLeaf::InterpolationInConstraintString { .. }
                | ParseErrorLeaf::UnavailableSecret(_)
                | ParseErrorLeaf::ValueWalk(_)
                | ParseErrorLeaf::ProtectedFile(_)
                | ParseErrorLeaf::KeywordAsName { .. }
                | ParseErrorLeaf::RequireOutsideArguments { .. }
                | ParseErrorLeaf::ForKey(_)
                | ParseErrorLeaf::ValueKeyedSubscript { .. }
                | ParseErrorLeaf::ForIterableShape { .. }
                | ParseErrorLeaf::IntegerArithmetic { .. }
                | ParseErrorLeaf::DeferredForBodyUnsupported(_)
                | ParseErrorLeaf::UnresolvedDeclarationType { .. }
                | ParseErrorLeaf::UnknownFunction { .. }
                | ParseErrorLeaf::ReservedResourceAttribute { .. }
                | ParseErrorLeaf::BackendValueNotKnown(_)
                | ParseErrorLeaf::SecretDerivedBackendAttribute { .. }
                | ParseErrorLeaf::InvalidResourceType(_)
                | ParseErrorLeaf::UndefinedDeferredIterable { .. }
                | ParseErrorLeaf::InternalError { .. }
                | ParseErrorLeaf::RecursiveFunction(_)
                | ParseErrorLeaf::CyclicLetBinding { .. }
                | ParseErrorLeaf::UserFunctionError(_)
                | ParseErrorLeaf::UnboundLoopRead { span: Some(_), .. }
                | ParseErrorLeaf::UndefinedIdentifier { span: Some(_), .. } => {}
            }
        }
        vec![ParseDiagnostic::Parser(ParserDiagnostic::new(
            message,
            ParseDiagnosticLocation::Source {
                file: file.map(Path::to_path_buf),
                range,
            },
        ))]
    }
}

struct ParseErrorInFile<'a> {
    error: &'a ParseError,
    file: &'a Path,
}

impl std::fmt::Display for ParseErrorInFile<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(error) = self.error.provider_function_error() {
            return std::fmt::Display::fmt(&error, f);
        }
        if ParseError::omit_display_context([Some(self.error)]) {
            for (index, diagnostic) in self
                .error
                .diagnostics(Some(self.file), ParseDiagnosticStyle::Machine)
                .iter()
                .enumerate()
            {
                if index > 0 {
                    writeln!(f)?;
                }
                write!(f, "{diagnostic}")?;
            }
            Ok(())
        } else {
            write!(f, "{}: {}", self.file.display(), self.error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_findings_keep_their_payloads_through_every_parse_wrapper() {
        let path = Path::new("/project/findings.crn");
        let context = super::super::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let error = super::super::parse_file(
            "let first = secret('private')\nlet second = secret('private')\n",
            path,
            &context,
        )
        .unwrap_err();
        let findings = error.secret_position_report().unwrap().findings().to_vec();
        assert_eq!(findings.len(), 2);
        let location = findings[0].location().clone();
        let error = ParseError::DeferredForBodyTemplate {
            line: 1,
            header: super::super::AuthoredExpressionText::test_for_header(
                "let rows = for item in missing.items { mock.test.resource {} }",
            ),
            span: location.span(),
            error: Box::new(ParseError::Located {
                path: "/project/other.crn".into(),
                error: Box::new(ParseError::AtElement(Box::new(super::super::Located::new(
                    location, error,
                )))),
            }),
        };
        for style in [
            ParseDiagnosticStyle::Machine,
            ParseDiagnosticStyle::Editor,
            ParseDiagnosticStyle::EditorBuffer,
            ParseDiagnosticStyle::Display,
            ParseDiagnosticStyle::ErrorChain {
                relative_to: Some(Path::new("/project")),
            },
        ] {
            let diagnostics = error.diagnostics(Some(Path::new("fallback.crn")), style);
            assert_eq!(diagnostics.len(), findings.len());
            for (diagnostic, expected) in diagnostics.into_iter().zip(&findings) {
                match diagnostic {
                    ParseDiagnostic::Finding(finding) => assert_eq!(&finding, expected),
                    ParseDiagnostic::ProviderSecret(finding) => {
                        panic!("unexpected provider secret finding: {finding:?}")
                    }
                    ParseDiagnostic::Parser(parser) => {
                        panic!("finding lost its identity: {parser:?}")
                    }
                }
            }
        }
    }

    #[test]
    fn parse_error_diagnostic_context_keeps_public_display_and_relative_paths() {
        let context = super::super::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = super::super::parse_file(
            "let child = use { source = './child' }\nchild {}\n",
            Path::new("/project/main.crn"),
            &context,
        )
        .unwrap();
        let location = parsed.module_calls[0].id().module_name_location().clone();
        let span = location.span();
        let error = ParseError::Located {
            path: "/project/main.crn".into(),
            error: Box::new(ParseError::AtElement(Box::new(super::super::Located::new(
                location,
                ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                    line: 2,
                    message: "public failure".into(),
                }),
            )))),
        };
        let absolute = error.diagnostics(None, ParseDiagnosticStyle::Display);
        assert_eq!(absolute.len(), 1);
        match &absolute[0] {
            ParseDiagnostic::Parser(parser) => assert_eq!(parser.message(), error.to_string()),
            ParseDiagnostic::ProviderSecret(finding) => {
                panic!("public error became a provider secret finding: {finding:?}")
            }
            ParseDiagnostic::Finding(finding) => {
                panic!("public error became a finding: {finding:?}")
            }
        }
        let relative = error.diagnostics(
            None,
            ParseDiagnosticStyle::ErrorChain {
                relative_to: Some(Path::new("/project")),
            },
        );
        assert_eq!(relative.len(), 1);
        assert_eq!(
            relative[0].message(),
            format!(
                "main.crn: main.crn:{}:{}: Invalid expression at line 2: public failure",
                span.start_line(),
                span.start_column(),
            )
        );
        for inner in [
            error,
            ParseError::Leaf(ParseErrorLeaf::InvalidFloatLiteral {
                line: 2,
                source: super::super::FloatLiteralError::Syntax(
                    "invalid".parse::<f64>().unwrap_err(),
                ),
            }),
        ] {
            let template = ParseError::DeferredForBodyTemplate {
                line: 1,
                header: super::super::AuthoredExpressionText::test_for_header(
                    "let rows = for item in missing.items { mock.test.resource {} }",
                ),
                span,
                error: Box::new(inner),
            };
            for style in [
                ParseDiagnosticStyle::Machine,
                ParseDiagnosticStyle::Editor,
                ParseDiagnosticStyle::EditorBuffer,
                ParseDiagnosticStyle::Display,
                ParseDiagnosticStyle::ErrorChain {
                    relative_to: Some(Path::new("/project")),
                },
            ] {
                let diagnostics = template.diagnostics(None, style);
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(diagnostics[0].message(), template.to_string());
            }
        }
    }
}
