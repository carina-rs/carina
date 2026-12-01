//! Parse-time error and warning types.
//!
//! Extracted from `parser/mod.rs` per #2263 (part 2/2).

use super::SourceSpan;
use crate::eval_value::EvalValueError;
use crate::resource::InsideSecret;
use crate::validation::secret_uses::SecretUseReport;
use std::path::{Path, PathBuf};

pub(super) const REQUIRE_OUTSIDE_ARGUMENTS_MESSAGE: &str =
    "`require` must be written inside an `arguments` block";

pub const SINGLE_QUOTED_INTERPOLATION_WARNING_MESSAGE: &str = "single-quoted string contains '${...}' which is not interpolated; use double quotes (\"...\") for interpolation, or keep single quotes if the literal text is intended";

/// A body kind that cannot be expanded after a deferred `for` iterable
/// becomes known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeferredForBodyKind {
    ModuleCall { name: String },
    Read { resource_type: String },
}

impl std::fmt::Display for DeferredForBodyKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ModuleCall { name } => write!(f, "module call `{name}`"),
            Self::Read { resource_type } => write!(f, "read `{resource_type}`"),
        }
    }
}

/// State of the iterable at the final post-module-expansion conversion seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredForIterableResolution {
    StillDeferred,
    DependsOnEnclosingModuleArgument,
    ConcreteAfterModuleArgumentSubstitution,
}

/// Details for a deferred `for` body that cannot cross the final module
/// expansion seam.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", format_deferred_for_body_unsupported(*line, header, body, *iterable_resolution, phase_detail.as_deref(), *value_keys_pending))]
pub struct DeferredForBodyUnsupportedError {
    pub line: usize,
    pub header: super::AuthoredExpressionText,
    pub body: DeferredForBodyKind,
    pub span: SourceSpan,
    pub iterable_resolution: DeferredForIterableResolution,
    pub phase_detail: Option<String>,
    pub value_keys_pending: bool,
}

/// Typed identity and authored token span for an unresolved declaration type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnresolvedTypeToken {
    name: String,
    span: SourceSpan,
}

impl UnresolvedTypeToken {
    pub(crate) fn new(name: impl Into<String>, span: SourceSpan) -> Self {
        Self {
            name: name.into(),
            span,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn span(&self) -> SourceSpan {
        self.span
    }
}

/// Why a float literal could not be admitted into the value tree.
#[derive(Debug)]
pub enum FloatLiteralError {
    Syntax(std::num::ParseFloatError),
    NonFinite(crate::NonFiniteFloatError),
}

impl std::fmt::Display for FloatLiteralError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Syntax(_) => f.write_str("failed to parse float literal"),
            Self::NonFinite(_) => f.write_str("failed to admit float literal"),
        }
    }
}

impl std::error::Error for FloatLiteralError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Syntax(source) => Some(source),
            Self::NonFinite(source) => Some(source),
        }
    }
}

pub(crate) fn parse_float_literal(text: &str, line: usize) -> Result<crate::FiniteF64, ParseError> {
    let admit = || {
        let raw = text.parse::<f64>().map_err(FloatLiteralError::Syntax)?;
        crate::FiniteF64::new(raw).map_err(FloatLiteralError::NonFinite)
    };
    admit().map_err(|source| ParseError::InvalidFloatLiteral { line, source })
}

/// A key-admission leaf created only together with its declaration ownership.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct ForKeyDiagnostic {
    error: crate::resource::ForKeyError,
    span: SourceSpan,
}

/// Parse error.
///
/// Even code compiled in this crate cannot pair an independently constructed
/// pest error with another source's admission:
///
/// ```compile_fail,E0599
/// # include!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/internal_rule_input_doctest.rs"));
/// fn mismatched_admission() -> crate::parser::ParseError {
///     let error: pest::error::Error<crate::parser::Rule> = pest::error::Error::new_from_pos(
///         pest::error::ErrorVariant::CustomError { message: "invalid input".into() },
///         pest::Position::from_start("secret('CANARY'"),
///     );
///     crate::parser::ParseError::syntax(error, crate::parser::failed_file_text(""))
/// }
/// # fn main() {}
/// ```
///
/// ```compile_fail
/// use carina_core::parser::{Rule, ParseError};
/// fn without_source(error: pest::error::Error<Rule>) -> ParseError {
///     error.into()
/// }
/// ```
///
/// Consumers cannot convert hand-built line numbers into a scoped finding:
///
/// ```compile_fail,E0624
/// use carina_core::parser::ParseError;
/// let error = ParseError::InvalidExpression { line: 42, message: "error".into() };
/// let _ = error.in_file("arbitrary.crn");
/// ```
///
/// Only the parser can attach an existing element location to an error:
///
/// ```compile_fail,E0624
/// use carina_core::parser::{DeclarationLocation, ParseError};
/// fn fabricate(location: &DeclarationLocation) {
///     let error = ParseError::InvalidExpression { line: 42, message: "error".into() };
///     let _ = error.at(location);
/// }
/// ```
///
/// ```compile_fail,E0639
/// use carina_core::parser::ParseError;
/// let _ = ParseError::Located {
///     path: "arbitrary.crn".into(),
///     error: Box::new(ParseError::InvalidExpression { line: 42, message: "error".into() }),
/// };
/// ```
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// A live parser inventory lost a required authored correspondence.
    #[error(transparent)]
    RetainedEvidence(#[from] super::retained::MissingEvidence),
    /// Failures crossing an intrinsic secret boundary retain only their location.
    #[error(
        "Invalid expression at line {line}: {}",
        crate::resource::INSIDE_SECRET_MESSAGE
    )]
    InsideSecret { line: usize },

    #[error(
        "Invalid constraint at line {line}: secret(...) is not allowed in constraint expressions"
    )]
    SecretInConstraint { line: usize },

    #[error(
        "Invalid constraint at line {line}, column {column}: interpolation is not supported in a {kind}"
    )]
    InterpolationInConstraintString {
        kind: super::ConstraintStringPosition,
        line: usize,
        column: usize,
        span: SourceSpan,
    },

    /// A runtime function selected historical evidence without its plaintext.
    #[error(transparent)]
    UnavailableSecret(#[from] crate::resource::UnavailableSecretError),

    #[error("value traversal failed")] // error-chain: caller-renders-sources
    ValueWalk(
        #[from]
        #[source]
        crate::value_walk::WalkError,
    ),

    /// A semantic parse/evaluation error whose expression is owned by another
    /// file in the same directory. The inner error retains the precise line;
    /// this wrapper retains which document that line belongs to.
    #[error("{}", .error.display_in_file(path))]
    #[non_exhaustive]
    Located {
        path: PathBuf,
        error: Box<ParseError>,
    },

    /// An evaluation failure retaining its parser-owned expression location.
    #[error(transparent)]
    AtElement(Box<super::Located<ParseError>>),

    #[error("{0}")]
    ProtectedFile(super::ProtectedParseFailure),

    // A pest diagnostic is a terminal, already formatted leaf. Keep it in
    // Display and do not expose it again through Error::source.
    #[error("Syntax error: {0}")]
    Syntax(super::SyntaxDiagnostic),

    #[error("Syntax error at {}:{}: {REQUIRE_OUTSIDE_ARGUMENTS_MESSAGE}", span.start_line(), span.start_column())]
    RequireOutsideArguments { span: SourceSpan },

    #[error("Invalid expression at line {line}: {message}")]
    InvalidExpression { line: usize, message: String },

    #[error("{0}")]
    ForKey(ForKeyDiagnostic),

    #[error(
        "This loop is value-keyed; use a string subscript, or `for (i, x) in ...` for index addressing."
    )]
    ValueKeyedSubscript { span: SourceSpan },
    #[error("{error}")]
    ForIterableShape {
        error: super::ShapeMismatch,
        span: SourceSpan,
    },

    #[error("Invalid expression at line {line}{column}: {diagnostic}", column = .diagnostic.column_suffix())]
    InvalidAuthoredExpression {
        line: usize,
        diagnostic: super::AuthoredExpressionDiagnostic,
    },

    #[error("Invalid expression at line {line}: {error}")]
    Evaluation {
        line: usize,
        error: Box<crate::resolver::ResolutionError>,
    },

    #[error("Invalid float literal at line {line}")] // error-chain: caller-renders-sources
    InvalidFloatLiteral {
        line: usize,
        #[source]
        source: FloatLiteralError,
    },

    /// Operator-local arithmetic diagnostic. Columns are one-based and the
    /// end column is exclusive so LSP can highlight the authored operator.
    #[error("Invalid integer arithmetic at line {line}, column {column}: {message}")]
    IntegerArithmetic {
        line: usize,
        column: usize,
        end_column: usize,
        message: String,
    },

    #[error(
        "Invalid {kind} expression at line {line}: an unbound {kind} cannot contain `read`; bind the {kind} expression with `let` so the data source has an address"
    )]
    UnboundLoopRead {
        kind: crate::resource::LoopKind,
        line: usize,
        span: Option<super::SourceSpan>,
    },

    #[error("{0}")]
    DeferredForBodyUnsupported(Box<DeferredForBodyUnsupportedError>),

    #[error(
        "Deferred `for` expression `{header}` at line {line} cannot build its body template because its loop value is not known at plan time: {error}"
    )]
    DeferredForBodyTemplate {
        line: usize,
        header: super::AuthoredExpressionText,
        span: SourceSpan,
        error: Box<ParseError>,
    },

    /// Provider-aware parsing could not resolve a type annotation. The
    /// rendered message is deliberately separate from the typed token used by
    /// diagnostic coverage and deduplication.
    #[error("Invalid expression at line {line}: {message}")]
    UnresolvedDeclarationType {
        token: UnresolvedTypeToken,
        line: usize,
        message: String,
    },

    /// A call whose name is neither a declared user function nor a builtin.
    /// Keeping this structured lets the declaration prepass defer forward and
    /// sibling calls without treating a genuinely unknown name as a builtin.
    #[error("Invalid expression at line {line}: Unknown function '{name}'")]
    UnknownFunction {
        name: String,
        line: usize,
        /// One-based source column of the function name.
        column: usize,
    },

    #[error(
        "Reserved attribute name '{attribute}' at line {line}, column {column}: names starting with '_' are reserved for Carina"
    )]
    ReservedResourceAttribute {
        attribute: String,
        line: usize,
        column: usize,
        end_line: usize,
        end_column: usize,
    },

    #[error(
        "Invalid expression at line {line}: backend {backend_type} attribute '{attribute}' must be a plain string or other non-secret value; secret()- and decrypt()-derived values are not allowed"
    )]
    SecretDerivedBackendAttribute {
        backend_type: String,
        attribute: super::AttributeKey,
        line: usize,
        start_column: usize,
        end_column: usize,
    },

    #[error(
        "Invalid expression at line {line}: interpolation is not allowed in this string literal"
    )]
    InterpolationNotAllowedInLiteralString { line: usize },

    #[error("Invalid expression at line {line}: {error}")]
    InvalidResourceIdentity {
        line: usize,
        error: crate::resource::ResourceIdentityError,
    },

    #[error("Invalid resource type: {0}")]
    InvalidResourceType(String),

    #[error("Duplicate binding at line {line}: {name}")]
    DuplicateBinding { name: String, line: usize },

    #[error("{}", format_undefined_identifier(name, suggestion.as_deref(), in_scope))]
    UndefinedIdentifier {
        name: String,
        line: usize,
        /// Exact authored expression span when the reporting seam retains it.
        /// Older identifier checks that only know a line leave this as `None`.
        span: Option<Box<SourceSpan>>,
        /// Edit-distance close match among in-scope bindings, if any.
        /// Filled by the check site when a `suggest_similar_name` result is
        /// available; None for hand-constructed errors.
        suggestion: Option<String>,
        /// Concrete binding names in scope at the check site, sorted for
        /// deterministic rendering. Empty when no bindings have been
        /// declared at all.
        in_scope: Vec<String>,
    },

    /// A bare deferred-`for` iterable that remained unbound after the
    /// directory binding namespace was known. This is distinct from an
    /// ordinary spanned identifier error so module-call ownership is decided
    /// by semantic origin rather than by the incidental presence of a span.
    #[error("{}", format_undefined_identifier(name, suggestion.as_deref(), in_scope))]
    UndefinedDeferredIterable {
        name: String,
        line: usize,
        span: Box<SourceSpan>,
        suggestion: Option<String>,
        in_scope: Vec<String>,
    },

    #[error("Internal parser error: expected {expected} in {context}")]
    InternalError { expected: String, context: String },

    #[error("Recursive function call detected: {0}")]
    RecursiveFunction(String),

    #[error("{}", format_cyclic_let_binding(chain))]
    CyclicLetBinding {
        chain: Vec<crate::resource::DiagnosticPath<crate::resource::RelativeBindingName>>,
    },

    #[error("User-defined function error: {0}")]
    UserFunctionError(String),
}

/// One context layer; callers choose whether to descend into its cause.
pub(crate) enum ParseErrorLayer<'a> {
    AtElement {
        finding: &'a super::Located<ParseError>,
        inner: &'a ParseError,
    },
    Located {
        path: &'a Path,
        inner: &'a ParseError,
    },
    DeferredForBodyTemplate {
        line: usize,
        header: &'a super::AuthoredExpressionText,
        span: SourceSpan,
        inner: &'a ParseError,
    },
    Leaf,
}

fn format_cyclic_let_binding(
    chain: &[crate::resource::DiagnosticPath<crate::resource::RelativeBindingName>],
) -> String {
    let rendered = chain
        .iter()
        .map(crate::resource::DiagnosticPath::to_dot_string)
        .collect::<Vec<_>>()
        .join(" -> ");
    if chain.len() == 2 && chain[0] == chain[1] {
        format!(
            "Cyclic let binding detected: {rendered}; a `let` binding cannot reference itself; \
             remove this line or replace the RHS with a real value"
        )
    } else {
        format!("Cyclic let binding detected: {rendered}")
    }
}

fn format_deferred_for_body_unsupported(
    line: usize,
    header: &super::AuthoredExpressionText,
    body: &DeferredForBodyKind,
    iterable_resolution: DeferredForIterableResolution,
    phase_detail: Option<&str>,
    value_keys_pending: bool,
) -> String {
    let header = header.as_str();
    let message = match iterable_resolution {
        DeferredForIterableResolution::StillDeferred => format!(
            "Deferred `for` expression `{header}` at line {line} cannot use {body}: its iterable \
             is still unresolved after module expansion, and only a managed resource body can be \
             deferred until apply. Iterate over a value known before module expansion, or put \
             managed resources directly in the loop body"
        ),
        DeferredForIterableResolution::DependsOnEnclosingModuleArgument => format!(
            "Deferred `for` expression `{header}` at line {line} cannot use {body}: its iterable \
             still depends on an enclosing module argument at this module-expansion boundary, \
             and replaying {body} after nested module expansion is not supported. Move the loop \
             to the caller where that argument is supplied, or put managed resources directly \
             in the loop body"
        ),
        DeferredForIterableResolution::ConcreteAfterModuleArgumentSubstitution => format!(
            "Deferred `for` expression `{header}` at line {line} cannot use {body}: its iterable \
             is concrete after module argument substitution, but replaying {body} after module \
             expansion is not supported. Move the loop to the caller where the iterable is known \
             during parsing, or put managed resources directly in the loop body"
        ),
    };
    let message =
        phase_detail.map_or_else(|| message.clone(), |detail| format!("{message}. {detail}"));
    if value_keys_pending {
        let separator = if message.ends_with('.') { " " } else { ". " };
        format!("{message}{separator}Use `for (i, x) in ...`.")
    } else {
        message
    }
}

/// Render the `UndefinedIdentifier` message. When a close match exists
/// (`suggestion`), lead with `Did you mean ...?`. Otherwise list the
/// concrete in-scope names so the reader learns what is available,
/// followed by the abstract list of binding kinds as a trailing aside.
/// See #2038.
fn format_undefined_identifier(
    name: &str,
    suggestion: Option<&str>,
    in_scope: &[String],
) -> String {
    if let Some(s) = suggestion {
        return format!("Undefined identifier `{}`. Did you mean `{}`?", name, s);
    }
    let kinds = "let / upstream_state / read / module / function / for / fn / arguments";
    if in_scope.is_empty() {
        format!(
            "Undefined identifier `{}`: no bindings are in scope ({})",
            name, kinds,
        )
    } else {
        format!(
            "Undefined identifier `{}`. In-scope names: {} ({})",
            name,
            in_scope.join(", "),
            kinds,
        )
    }
}

/// A non-fatal diagnostic from parsing or providerless validation finalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarningKind {
    ProviderSchemasNotLoaded,
    DeferredFor,
    SingleQuotedInterpolation,
    UnusedForBinding,
}

/// 1-indexed source span for a parse warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseWarningSpan {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    /// 1-indexed exclusive end column for single-line spans.
    pub end_column: usize,
}

/// A structured warning emitted during parsing (non-fatal).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseWarning {
    /// Full source path of the file this warning originated from
    /// (stamped by `config_loader` after parsing). `None` at parse time;
    /// always `Some` once the warning reaches CLI/LSP callers.
    pub file: Option<String>,
    pub line: usize,
    pub kind: WarningKind,
    pub span: Option<ParseWarningSpan>,
    pub message: String,
}

impl ParseError {
    /// Classify exactly one layer, explicitly accounting for every variant so
    /// a new context wrapper cannot silently become a leaf in any walker.
    pub(crate) fn layer(&self) -> ParseErrorLayer<'_> {
        match self {
            Self::AtElement(finding) => ParseErrorLayer::AtElement {
                finding,
                inner: finding.detail(),
            },
            Self::Located { path, error } => ParseErrorLayer::Located { path, inner: error },
            Self::DeferredForBodyTemplate {
                line,
                header,
                span,
                error,
            } => ParseErrorLayer::DeferredForBodyTemplate {
                line: *line,
                header,
                span: *span,
                inner: error,
            },
            Self::RetainedEvidence(_)
            | Self::InsideSecret { .. }
            | Self::SecretInConstraint { .. }
            | Self::InterpolationInConstraintString { .. }
            | Self::UnavailableSecret(_)
            | Self::ValueWalk(_)
            | Self::ProtectedFile(_)
            | Self::Syntax(_)
            | Self::RequireOutsideArguments { .. }
            | Self::InvalidExpression { .. }
            | Self::ForKey(_)
            | Self::ValueKeyedSubscript { .. }
            | Self::ForIterableShape { .. }
            | Self::InvalidAuthoredExpression { .. }
            | Self::Evaluation { .. }
            | Self::InvalidFloatLiteral { .. }
            | Self::IntegerArithmetic { .. }
            | Self::UnboundLoopRead { .. }
            | Self::DeferredForBodyUnsupported(_)
            | Self::UnresolvedDeclarationType { .. }
            | Self::UnknownFunction { .. }
            | Self::ReservedResourceAttribute { .. }
            | Self::SecretDerivedBackendAttribute { .. }
            | Self::InterpolationNotAllowedInLiteralString { .. }
            | Self::InvalidResourceIdentity { .. }
            | Self::InvalidResourceType(_)
            | Self::DuplicateBinding { .. }
            | Self::UndefinedIdentifier { .. }
            | Self::UndefinedDeferredIterable { .. }
            | Self::InternalError { .. }
            | Self::RecursiveFunction(_)
            | Self::CyclicLetBinding { .. }
            | Self::UserFunctionError(_) => ParseErrorLayer::Leaf,
        }
    }

    /// Whether this failure rejected an intrinsic outside its authored position.
    /// Protection preserves this classification without retaining error text.
    pub fn is_secret_position_failure(&self) -> bool {
        self.secret_position_report().is_some()
    }

    /// The parser's original position judgement, without source or payload text.
    pub fn secret_position_report(&self) -> Option<&SecretUseReport> {
        match self.layer() {
            ParseErrorLayer::Located { inner, .. }
            | ParseErrorLayer::AtElement { inner, .. }
            | ParseErrorLayer::DeferredForBodyTemplate { inner, .. } => {
                inner.secret_position_report()
            }
            ParseErrorLayer::Leaf => {
                if let Self::ProtectedFile(failure) = self {
                    failure.secret_position_report()
                } else {
                    None
                }
            }
        }
    }

    pub fn protected_failure(&self) -> Option<&super::ProtectedParseFailure> {
        match self.layer() {
            ParseErrorLayer::Located { inner, .. } | ParseErrorLayer::AtElement { inner, .. } => {
                inner.protected_failure()
            }
            ParseErrorLayer::DeferredForBodyTemplate { .. } => None,
            ParseErrorLayer::Leaf => {
                if let Self::ProtectedFile(failure) = self {
                    Some(failure)
                } else {
                    None
                }
            }
        }
    }

    /// Parser-owned coordinates; line-only errors do not invent a range.
    pub fn diagnostic_range(&self) -> Option<ParseWarningSpan> {
        let from_span = |span: SourceSpan| ParseWarningSpan {
            start_line: span.start_line(),
            start_column: span.start_column(),
            end_line: span.end_line(),
            end_column: span.end_column(),
        };
        match self.layer() {
            ParseErrorLayer::Located { inner, .. } => return inner.diagnostic_range(),
            ParseErrorLayer::AtElement { finding, .. } => {
                return Some(from_span(finding.location().span()));
            }
            ParseErrorLayer::DeferredForBodyTemplate { span, .. } => return Some(from_span(span)),
            ParseErrorLayer::Leaf => {}
        }
        match self {
            Self::InvalidAuthoredExpression { diagnostic, .. } => diagnostic.range(),
            Self::InterpolationInConstraintString { span, .. }
            | Self::RequireOutsideArguments { span } => Some(from_span(*span)),
            Self::ProtectedFile(failure) => Some(failure.range().clone()),
            Self::Syntax(error) => {
                let (start, end) = match error.line_col {
                    pest::error::LineColLocation::Pos(position) => (position, position),
                    pest::error::LineColLocation::Span(start, end) => (start, end),
                };
                Some(ParseWarningSpan {
                    start_line: start.0,
                    start_column: start.1,
                    end_line: end.0,
                    end_column: end.1,
                })
            }
            Self::IntegerArithmetic {
                line,
                column,
                end_column,
                ..
            } => Some(ParseWarningSpan {
                start_line: *line,
                start_column: *column,
                end_line: *line,
                end_column: *end_column,
            }),
            Self::SecretDerivedBackendAttribute {
                line,
                start_column,
                end_column,
                ..
            } => Some(ParseWarningSpan {
                start_line: *line,
                start_column: *start_column,
                end_line: *line,
                end_column: *end_column,
            }),
            Self::UnresolvedDeclarationType { token, .. } => Some(from_span(token.span())),
            Self::ReservedResourceAttribute {
                line,
                column,
                end_line,
                end_column,
                ..
            } => Some(ParseWarningSpan {
                start_line: *line,
                start_column: *column,
                end_line: *end_line,
                end_column: *end_column,
            }),
            Self::UnknownFunction { name, line, column } => Some(ParseWarningSpan {
                start_line: *line,
                start_column: *column,
                end_line: *line,
                end_column: *column + name.chars().count(),
            }),
            Self::ForKey(diagnostic) => Some(from_span(diagnostic.span)),
            Self::ValueKeyedSubscript { span } | Self::ForIterableShape { span, .. } => {
                Some(from_span(*span))
            }
            Self::DeferredForBodyUnsupported(details) => Some(from_span(details.span)),
            Self::UnboundLoopRead {
                span: Some(span), ..
            } => Some(from_span(*span)),
            Self::UndefinedDeferredIterable { span, .. }
            | Self::UndefinedIdentifier {
                span: Some(span), ..
            } => Some(from_span(**span)),
            _ => None,
        }
    }

    pub(crate) fn from_resolution(error: crate::resolver::ResolutionError, line: usize) -> Self {
        use crate::resolver::ResolutionError;
        match error {
            ResolutionError::Message(message) => Self::InvalidExpression { line, message },
            ResolutionError::UnavailableSecret(error) => Self::UnavailableSecret(error),
            ResolutionError::InsideSecret {} => Self::InsideSecret { line },
            error @ (ResolutionError::SecretInPublicPosition(_)
            | ResolutionError::CollectionPayload(_)
            | ResolutionError::Knowledge(_)
            | ResolutionError::AdmissionConstraints(_)
            | ResolutionError::Context { .. }) => Self::Evaluation {
                line,
                error: Box::new(error),
            },
        }
    }
    pub(crate) fn inside_secret_at(self, fallback_line: usize) -> Self {
        if self.is_secret_position_failure() {
            return self;
        }
        match self.layer() {
            ParseErrorLayer::Located { .. } => {
                let Self::Located { path, error } = self else {
                    unreachable!("layer identified a file wrapper")
                };
                return Self::Located {
                    path,
                    error: Box::new(error.inside_secret_at(fallback_line)),
                };
            }
            ParseErrorLayer::AtElement { .. } => {
                let Self::AtElement(finding) = self else {
                    unreachable!("layer identified an element wrapper")
                };
                let (location, error) = (*finding).into_parts();
                return Self::AtElement(Box::new(super::Located::new(
                    location,
                    error.inside_secret_at(fallback_line),
                )));
            }
            ParseErrorLayer::DeferredForBodyTemplate { .. } => {
                return Self::InsideSecret {
                    line: fallback_line,
                };
            }
            ParseErrorLayer::Leaf => {}
        }
        match self {
            Self::UnavailableSecret(error) => Self::UnavailableSecret(error.inside_secret()),
            Self::Evaluation { line, error } => {
                Self::from_resolution((*error).inside_secret(), line)
            }
            Self::ValueWalk(error) => Self::ValueWalk(error),
            Self::InsideSecret { line } => Self::InsideSecret { line },
            error => {
                let line = match error {
                    Self::InvalidExpression { line, .. }
                    | Self::InvalidAuthoredExpression { line, .. }
                    | Self::IntegerArithmetic { line, .. }
                    | Self::SecretInConstraint { line }
                    | Self::UnknownFunction { line, .. }
                    | Self::UndefinedIdentifier { line, .. }
                    | Self::DuplicateBinding { line, .. }
                    | Self::UnresolvedDeclarationType { line, .. } => line,
                    _ => fallback_line,
                };
                Self::InsideSecret { line }
            }
        }
    }

    pub(crate) fn in_file(self, path: impl Into<PathBuf>) -> Self {
        if matches!(
            self.layer(),
            ParseErrorLayer::Located { .. } | ParseErrorLayer::AtElement { .. }
        ) || self.is_secret_position_failure()
        {
            self
        } else {
            Self::Located {
                path: path.into(),
                error: Box::new(self),
            }
        }
    }

    pub(in crate::parser) fn at(self, location: &super::DeclarationLocation) -> Self {
        match self.layer() {
            ParseErrorLayer::AtElement { .. } => self,
            ParseErrorLayer::Located { path, .. } if path == location.file().path() => {
                let Self::Located { error, .. } = self else {
                    unreachable!("layer identified a file wrapper")
                };
                (*error).at(location)
            }
            ParseErrorLayer::Located { .. }
            | ParseErrorLayer::DeferredForBodyTemplate { .. }
            | ParseErrorLayer::Leaf => {
                Self::AtElement(Box::new(super::Located::new(location.clone(), self)))
            }
        }
    }

    pub(crate) fn into_element_at(
        self,
        location: &super::DeclarationLocation,
    ) -> super::Located<Self> {
        let error = self.at(location);
        match error.layer() {
            ParseErrorLayer::AtElement { .. } => {
                let Self::AtElement(finding) = error else {
                    unreachable!("layer identified an element wrapper")
                };
                *finding
            }
            ParseErrorLayer::Located { .. }
            | ParseErrorLayer::DeferredForBodyTemplate { .. }
            | ParseErrorLayer::Leaf => unreachable!("at always supplies element ownership"),
        }
    }

    pub(crate) fn for_admission_failure<B: crate::resource::BindingAddress>(
        error: crate::resource::ForAdmissionFailure<B>,
        location: &super::DeclarationLocation,
    ) -> Self {
        match error {
            crate::resource::ForAdmissionFailure::Shape(error) => Self::ForIterableShape {
                error,
                span: location.span(),
            }
            .at(location),
            crate::resource::ForAdmissionFailure::Knowledge(error) => {
                Self::from_resolution(error.into(), location.span().start_line()).at(location)
            }
        }
    }

    pub(crate) fn for_key(
        error: crate::resource::ForKeyError,
        location: &super::DeclarationLocation,
    ) -> Self {
        Self::AtElement(Box::new(Self::for_key_finding(error, location)))
    }

    pub(in crate::parser) fn for_key_finding(
        error: crate::resource::ForKeyError,
        location: &super::DeclarationLocation,
    ) -> super::Located<Self> {
        super::Located::new(
            location.clone(),
            Self::ForKey(ForKeyDiagnostic {
                error,
                span: location.span(),
            }),
        )
    }

    /// Borrow an existing parser-owned finding without constructing provenance.
    pub fn element_diagnostic(&self) -> Option<&super::Located<Self>> {
        match self.layer() {
            ParseErrorLayer::AtElement { finding, .. } => Some(finding),
            ParseErrorLayer::Located { inner, .. } => inner.element_diagnostic(),
            ParseErrorLayer::DeferredForBodyTemplate { .. } | ParseErrorLayer::Leaf => None,
        }
    }

    pub fn source_file(&self) -> Option<&Path> {
        match self.layer() {
            ParseErrorLayer::Located { path, .. } => Some(path),
            ParseErrorLayer::AtElement { finding, .. } => Some(finding.location().file().path()),
            ParseErrorLayer::DeferredForBodyTemplate { .. } => None,
            ParseErrorLayer::Leaf => {
                if let Self::ProtectedFile(failure) = self {
                    failure
                        .secret_position_report()
                        .and_then(|report| report.findings().first())
                        .map(|finding| finding.location().file().path())
                } else {
                    None
                }
            }
        }
    }

    pub(crate) fn from_eval_value(error: EvalValueError, line: usize) -> Self {
        if let EvalValueError::Secret(error) = error {
            return Self::from_resolution(error.into(), line);
        }
        ParseError::InvalidExpression {
            line,
            message: error.to_string(),
        }
    }

    pub(crate) fn integer_arithmetic(
        span: crate::integer_arithmetic::IntegerOperatorSpan,
        fallback_line: usize,
        error: impl std::fmt::Display,
    ) -> Self {
        let column = span.column().unwrap_or(1);
        Self::IntegerArithmetic {
            line: span.line().unwrap_or(fallback_line),
            column,
            end_column: column + 1,
            message: error.to_string(),
        }
    }

    pub(crate) fn unresolved_declaration_type(
        name: impl Into<String>,
        span: SourceSpan,
        message: String,
    ) -> Self {
        Self::UnresolvedDeclarationType {
            token: UnresolvedTypeToken::new(name, span),
            line: span.start_line(),
            message,
        }
    }

    /// Construct an `UndefinedIdentifier` error with did-you-mean suggestion
    /// and sorted in-scope binding list. `known_bindings` is the set of
    /// names that are in scope at the check site — they will be sorted
    /// and used to compute the close-match suggestion. See #2038.
    pub fn undefined_identifier(
        name: String,
        line: usize,
        known_bindings: Vec<String>,
    ) -> ParseError {
        Self::undefined_identifier_at(name, line, known_bindings, None)
    }

    pub(crate) fn undefined_identifier_at(
        name: String,
        line: usize,
        known_bindings: Vec<String>,
        span: Option<SourceSpan>,
    ) -> ParseError {
        let known_refs: Vec<&str> = known_bindings.iter().map(String::as_str).collect();
        let suggestion = crate::schema::suggest_similar_name(&name, &known_refs, &[]);
        let mut in_scope = known_bindings;
        in_scope.sort();
        ParseError::UndefinedIdentifier {
            name,
            line,
            span: span.map(Box::new),
            suggestion,
            in_scope,
        }
    }

    pub(crate) fn undefined_deferred_iterable(
        name: String,
        line: usize,
        known_bindings: Vec<String>,
        span: SourceSpan,
    ) -> ParseError {
        let known_refs: Vec<&str> = known_bindings.iter().map(String::as_str).collect();
        let suggestion = crate::schema::suggest_similar_name(&name, &known_refs, &[]);
        let mut in_scope = known_bindings;
        in_scope.sort();
        ParseError::UndefinedDeferredIterable {
            name,
            line,
            span: Box::new(span),
            suggestion,
            in_scope,
        }
    }
}

pub(super) fn undefined_identifier_error(
    known: &std::collections::HashSet<&str>,
    name: String,
    line: usize,
) -> ParseError {
    ParseError::undefined_identifier(name, line, known.iter().map(|s| s.to_string()).collect())
}

impl crate::resource::InsideSecret for ParseError {
    fn inside_secret(self) -> Self {
        self.inside_secret_at(0)
    }
}

impl From<crate::resource::SecretInPublicPosition> for ParseError {
    fn from(error: crate::resource::SecretInPublicPosition) -> Self {
        Self::from_resolution(error.into(), 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_layer_preserves_one_layer_and_its_metadata() {
        let context = super::super::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = super::super::parse_file(
            "let child = use { source = './child' }\nchild {}\n",
            Path::new("main.crn"),
            &context,
        )
        .unwrap();
        let location = parsed.module_calls[0].id().module_name_location().clone();
        let span = location.span();
        let header = super::super::AuthoredExpressionText::test_for_header(
            "for item in missing.items { mock.test.resource {} }",
        );
        let expected_header = header.as_str().to_owned();
        let error = ParseError::AtElement(Box::new(super::super::Located::new(
            location.clone(),
            ParseError::Located {
                path: "child/main.crn".into(),
                error: Box::new(ParseError::DeferredForBodyTemplate {
                    line: 23,
                    header,
                    span,
                    error: Box::new(ParseError::InvalidExpression {
                        line: 24,
                        message: "invalid body".into(),
                    }),
                }),
            },
        )));

        let ParseErrorLayer::AtElement { finding, inner } = error.layer() else {
            panic!("expected the outer element layer")
        };
        assert_eq!(finding.location(), &location);
        assert!(std::ptr::eq(inner, finding.detail()));

        let ParseErrorLayer::Located { path, inner } = inner.layer() else {
            panic!("expected the file layer, without skipping to its cause")
        };
        assert_eq!(path, Path::new("child/main.crn"));

        let ParseErrorLayer::DeferredForBodyTemplate {
            line,
            header,
            span: actual_span,
            inner,
        } = inner.layer()
        else {
            panic!("expected the template layer")
        };
        assert_eq!(line, 23);
        assert_eq!(header.as_str(), expected_header);
        assert_eq!(actual_span, span);
        assert!(matches!(inner.layer(), ParseErrorLayer::Leaf));
        assert!(matches!(
            inner,
            ParseError::InvalidExpression { line: 24, .. }
        ));
    }
}
