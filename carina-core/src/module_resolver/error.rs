//! Module resolution error type.

use crate::parser::{
    ModuleCallId, ParseDiagnostic, ParseDiagnosticLocation, ParseDiagnosticStyle, ParseError,
    ParseErrorLayer, ParseErrorLeaf, ParserDiagnostic,
};
use crate::validation::typecheck::TypeExprValueError;
use std::path::{Path, PathBuf};

use super::validation::ModuleConstraintDiagnostic;

/// Expansion preserves reference-owned findings instead of reducing them to a
/// call-wide value mismatch. Only the call-aware constructor selects the case.
#[derive(Debug)]
pub struct ModuleArgumentTypeError(ArgumentTypeFailure);

#[derive(Debug)]
enum ArgumentTypeFailure {
    Value(TypeExprValueError),
    Reference {
        original: TypeExprValueError,
        finding: Box<crate::parser::Located<crate::static_type::InferenceError>>,
    },
}

impl ModuleArgumentTypeError {
    pub(crate) fn at_call<B: crate::resource::BindingAddress>(
        call: &crate::parser::ModuleCall<crate::resource::ParserPlaceholder, B>,
        argument: &str,
        mismatch: TypeExprValueError,
    ) -> Self {
        let failure = match &mismatch {
            TypeExprValueError::InvalidAccess {
                error: crate::static_type::InferenceError::InferredUpstreamKind { error },
            } => {
                let error = error.clone().boundary(
                    argument,
                    format!(
                        "module call '{}': argument '{argument}': ",
                        crate::validation::module_call_label(call),
                    ),
                );
                let location = error.location().clone();
                ArgumentTypeFailure::Reference {
                    original: mismatch,
                    finding: Box::new(crate::parser::Located::new(
                        location,
                        crate::static_type::InferenceError::InferredUpstreamKind {
                            error: Box::new(error),
                        },
                    )),
                }
            }
            _ => ArgumentTypeFailure::Value(mismatch),
        };
        Self(failure)
    }

    pub(crate) fn expression_diagnostic(
        &self,
    ) -> Option<&crate::parser::Located<crate::static_type::InferenceError>> {
        match &self.0 {
            ArgumentTypeFailure::Reference { finding, .. } => Some(finding),
            ArgumentTypeFailure::Value(_) => None,
        }
    }

    pub(crate) fn value_error(&self) -> &TypeExprValueError {
        match &self.0 {
            ArgumentTypeFailure::Value(error)
            | ArgumentTypeFailure::Reference {
                original: error, ..
            } => error,
        }
    }
}

fn display_argument_type(
    module: &str,
    argument: &str,
    mismatch: &ModuleArgumentTypeError,
) -> String {
    match mismatch.expression_diagnostic() {
        Some(finding) => finding.to_string(),
        None => format!(
            "Invalid argument type for '{argument}' in module '{module}': {}",
            mismatch.value_error()
        ),
    }
}

/// Two or more resolver failures retained by a non-collecting API.
///
/// The field is private and construction is centralized in
/// [`ModuleError::from_errors`], so `ModuleError::Multiple` cannot represent
/// an empty or needlessly singleton failure.
#[derive(Debug)]
pub struct MultipleModuleErrors(Vec<ModuleError>);

impl MultipleModuleErrors {
    pub(crate) fn iter(&self) -> impl Iterator<Item = &ModuleError> {
        self.0.iter()
    }

    pub(crate) fn into_vec(self) -> Vec<ModuleError> {
        self.0
    }
}

impl std::fmt::Display for MultipleModuleErrors {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, error) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str("\n")?;
            }
            write!(formatter, "{error}")?;
        }
        Ok(())
    }
}

/// Source ownership attached to a resolver error.
#[derive(Debug, Clone, Copy)]
pub enum ModuleErrorCallSource<'a> {
    /// One concrete expansion failed.
    Failing(&'a ModuleCallId),
    /// An imported graph failed before one of its calls could be singled out.
    Owners(&'a [ModuleCallId]),
    /// The error has no meaningful source-local module-call anchor.
    Unavailable,
}

/// One semantic leaf with the outermost call ownership retained during
/// decomposition. Removing a multiple-error container cannot erase its anchor.
pub struct ModuleErrorDiagnostic<'a> {
    pub error: &'a ModuleError,
    pub call_source: ModuleErrorCallSource<'a>,
}

/// Module resolution error
#[derive(Debug, thiserror::Error)]
pub enum ModuleError {
    #[error(transparent)]
    AnalysisInvariant(#[from] crate::parser::AnalysisTreeError),
    /// Terminal providerless failure together with every unresolved type site.
    #[error("{error}\n{}", render_provider_type_warnings(.warnings))]
    WithProviderTypeWarnings {
        error: Box<ModuleError>,
        warnings: Vec<crate::parser::ParseWarning>,
    },
    #[error("{0}")]
    Multiple(MultipleModuleErrors),

    /// Resolver failure owned by concrete call sites in the containing
    /// configuration. Nested wrappers preserve the full import chain; editor
    /// diagnostics anchor at the outermost source identities.
    #[error("{error}")]
    OwnedByCalls {
        calls: Vec<ModuleCallId>,
        error: Box<ModuleError>,
    },

    /// Failure raised while expanding one concrete call site.
    #[error("{error}")]
    AtCall {
        call: ModuleCallId,
        error: Box<ModuleError>,
    },

    #[error("Module not found: {0}")]
    NotFound(String),

    #[error("Circular import detected: {0}")]
    CircularImport(String),

    #[error("Missing required argument '{argument}' for module '{module}'")]
    MissingArgument { module: String, argument: String },

    #[error("{}", display_argument_type(module, argument, mismatch))]
    InvalidArgumentType {
        module: String,
        argument: String,
        mismatch: Box<ModuleArgumentTypeError>,
    },

    #[error(
        "module call '{module}' argument '{argument}' in {source_path} at line {line}: {message}"
    )]
    BareStructuralHandleArgument {
        module: String,
        argument: String,
        source_path: String,
        line: usize,
        message: String,
    },

    /// Expansion diagnostics require a parser-owned location immediately.
    ///
    /// ```compile_fail,E0308
    /// use carina_core::module_resolver::ModuleError;
    /// let _ = ModuleError::ArgumentValueAccess {
    ///     module: "child".into(), source_path: "sibling.crn".into(), line: 1,
    ///     diagnostic: Box::new(None),
    /// };
    /// ```
    #[error("module '{module}' ({source_path}) at line {line}: {}", .diagnostic.detail())]
    ArgumentValueAccess {
        module: String,
        source_path: String,
        line: usize,
        diagnostic: Box<crate::parser::Located<crate::resolver::ResolutionError>>,
    },

    #[error(
        "binding '{binding}' is defined only in a dropped branch of condition `{condition}` in {source_path} at line {line}"
    )]
    DroppedConditionalBinding {
        binding: String,
        condition: String,
        source_path: PathBuf,
        line: usize,
    },

    #[error(
        "cannot publish a reusable module template with an unresolved argument-dependent `if` at {context}; instantiate the module with concrete arguments before plan or apply"
    )]
    UnexpandedModuleTemplate { context: String },

    #[error("Reference type validation failed: {0}")]
    ReferenceType(crate::validation::ExpansionBoundaryReferenceErrors),

    // An I/O error is a terminal leaf here. Keep its diagnostic in Display
    // and do not expose it a second time through Error::source.
    #[error("IO error: {0}")]
    Io(std::io::Error),

    #[error("Parse error: {0}")]
    Parse(ParseError),

    #[error("Parse error in {path}: {error}")]
    ParseInFile {
        path: PathBuf,
        error: Box<ParseError>,
    },

    /// Declaration type resolution remains typed through recursive module
    /// loading so the CLI/LSP finding can cover this resolver backstop without
    /// comparing rendered parse-error text.
    #[error(transparent)]
    TypeResolution(Box<crate::parser::Located<crate::validation::TypeResolutionDiagnostic>>),

    /// A used upstream reference cannot cross the expansion witness boundary
    /// without a checkable type. Preserve the expression driver's exact site.
    #[error(transparent)]
    ReportedExpression(crate::parser::retained::ReportedExpressionRejection),

    #[error("Unknown argument '{argument}' for module '{module}'")]
    UnknownArgument { module: String, argument: String },

    #[error("Unknown module: {0}")]
    UnknownModule(String),

    #[error(
        "provider blocks are not allowed inside modules. Define providers at the root configuration level."
    )]
    ProviderInModule,

    #[error(
        "state blocks (moved, removed, and import) are not allowed inside modules. Define state blocks at the root configuration level."
    )]
    StateBlockInModule,

    #[error(
        "backend blocks are not allowed inside modules. Define the backend at the root configuration level."
    )]
    BackendInModule,

    #[error(
        "upstream_state declarations are not allowed inside modules. Define upstream_state declarations at the root configuration level."
    )]
    UpstreamStateInModule,

    #[error(
        "exports blocks are not allowed inside modules. Define exports at the root configuration level."
    )]
    ExportsInModule,

    #[error(transparent)]
    Constraint(Box<ModuleConstraintDiagnostic>),

    #[error(
        "Module path '{path}' must be a directory. Single-file modules are not supported; put the module's .crn files in a directory and import the directory."
    )]
    NotADirectory { path: String },
}

impl From<std::io::Error> for ModuleError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<ParseError> for ModuleError {
    fn from(error: ParseError) -> Self {
        Self::Parse(error)
    }
}

impl ModuleError {
    pub(crate) fn with_provider_type_warnings(
        self,
        warnings: Vec<crate::parser::ParseWarning>,
    ) -> Self {
        let existing = self.provider_type_warnings();
        let warnings = warnings
            .into_iter()
            .filter(|warning| !existing.contains(&warning))
            .collect::<Vec<_>>();
        if warnings.is_empty() {
            return self;
        }
        let (error, mut all) = match self {
            Self::WithProviderTypeWarnings { error, warnings } => (error, warnings),
            error => (Box::new(error), Vec::new()),
        };
        for warning in warnings {
            if !all.contains(&warning) {
                all.push(warning);
            }
        }
        Self::WithProviderTypeWarnings {
            error,
            warnings: all,
        }
    }

    pub fn provider_type_warnings(&self) -> Vec<&crate::parser::ParseWarning> {
        match self {
            Self::WithProviderTypeWarnings { warnings, error } => warnings
                .iter()
                .chain(error.provider_type_warnings())
                .collect(),
            Self::OwnedByCalls { error, .. } | Self::AtCall { error, .. } => {
                error.provider_type_warnings()
            }
            Self::Multiple(errors) => errors
                .iter()
                .flat_map(Self::provider_type_warnings)
                .collect(),
            _ => Vec::new(),
        }
    }
    pub(crate) fn from_errors(errors: Vec<Self>) -> Option<Self> {
        let mut errors = errors.into_iter();
        let first = errors.next()?;
        let rest = errors.collect::<Vec<_>>();
        if rest.is_empty() {
            Some(first)
        } else {
            Some(Self::Multiple(MultipleModuleErrors(
                std::iter::once(first).chain(rest).collect(),
            )))
        }
    }

    pub(crate) fn with_owning_calls(self, calls: Vec<ModuleCallId>) -> Self {
        if calls.is_empty() {
            self
        } else {
            Self::OwnedByCalls {
                calls,
                error: Box::new(self),
            }
        }
    }

    pub(crate) fn with_failing_call(self, call: ModuleCallId) -> Self {
        Self::AtCall {
            call,
            error: Box::new(self),
        }
    }

    /// Outermost typed source ownership for this failure.
    pub fn call_source(&self) -> ModuleErrorCallSource<'_> {
        match self {
            Self::WithProviderTypeWarnings { error, .. } => error.call_source(),
            Self::Multiple(_errors) => ModuleErrorCallSource::Unavailable,
            Self::OwnedByCalls { calls, .. } => ModuleErrorCallSource::Owners(calls),
            Self::AtCall { call, .. } => ModuleErrorCallSource::Failing(call),
            Self::NotFound(_)
            | Self::CircularImport(_)
            | Self::MissingArgument { .. }
            | Self::InvalidArgumentType { .. }
            | Self::BareStructuralHandleArgument { .. }
            | Self::ArgumentValueAccess { .. }
            | Self::DroppedConditionalBinding { .. }
            | Self::UnexpandedModuleTemplate { .. }
            | Self::ReferenceType(_)
            | Self::AnalysisInvariant(_)
            | Self::ReportedExpression(_)
            | Self::TypeResolution(_)
            | Self::Io(_)
            | Self::Parse(_)
            | Self::ParseInFile { .. }
            | Self::UnknownArgument { .. }
            | Self::UnknownModule(_)
            | Self::ProviderInModule
            | Self::StateBlockInModule
            | Self::BackendInModule
            | Self::UpstreamStateInModule
            | Self::ExportsInModule
            | Self::Constraint(_)
            | Self::NotADirectory { .. } => ModuleErrorCallSource::Unavailable,
        }
    }

    pub(crate) fn failing_call(&self) -> Option<&ModuleCallId> {
        match self {
            Self::WithProviderTypeWarnings { error, .. } => error.failing_call(),
            Self::Multiple(_errors) => None,
            Self::OwnedByCalls { calls: _, error } => error.failing_call(),
            Self::AtCall { call, error } => error.failing_call().or(Some(call)),
            Self::NotFound(_)
            | Self::CircularImport(_)
            | Self::MissingArgument {
                module: _,
                argument: _,
            }
            | Self::InvalidArgumentType {
                module: _,
                argument: _,
                mismatch: _,
            }
            | Self::BareStructuralHandleArgument {
                module: _,
                argument: _,
                source_path: _,
                line: _,
                message: _,
            }
            | Self::ArgumentValueAccess {
                module: _,
                source_path: _,
                line: _,
                diagnostic: _,
            }
            | Self::DroppedConditionalBinding {
                binding: _,
                condition: _,
                source_path: _,
                line: _,
            }
            | Self::UnexpandedModuleTemplate { context: _ }
            | Self::ReferenceType(_)
            | Self::AnalysisInvariant(_)
            | Self::ReportedExpression(_)
            | Self::TypeResolution(_)
            | Self::Io(_)
            | Self::Parse(_)
            | Self::ParseInFile { path: _, error: _ }
            | Self::UnknownArgument {
                module: _,
                argument: _,
            }
            | Self::UnknownModule(_)
            | Self::ProviderInModule
            | Self::StateBlockInModule
            | Self::BackendInModule
            | Self::UpstreamStateInModule
            | Self::ExportsInModule
            | Self::Constraint(_)
            | Self::NotADirectory { path: _ } => None,
        }
    }

    /// Individual semantic failures before any terminal newline joining.
    pub fn individual_errors(&self) -> Vec<ModuleErrorDiagnostic<'_>> {
        fn collect<'a>(
            error: &'a ModuleError,
            owners: ModuleErrorCallSource<'a>,
            findings: &mut Vec<ModuleErrorDiagnostic<'a>>,
        ) {
            let owners = if matches!(owners, ModuleErrorCallSource::Unavailable) {
                error.call_source()
            } else {
                owners
            };
            match error {
                ModuleError::Multiple(errors) => {
                    for error in errors.iter() {
                        collect(error, owners, findings);
                    }
                }
                ModuleError::OwnedByCalls { error, .. }
                | ModuleError::AtCall { error, .. }
                | ModuleError::WithProviderTypeWarnings { error, .. } => {
                    collect(error, owners, findings)
                }
                error => findings.push(ModuleErrorDiagnostic {
                    error,
                    call_source: owners,
                }),
            }
        }
        let mut findings = Vec::new();
        collect(self, ModuleErrorCallSource::Unavailable, &mut findings);
        findings
    }

    /// Semantic leaf after removing typed import ownership wrappers.
    pub fn root_cause(&self) -> &Self {
        match self {
            Self::OwnedByCalls { error, .. }
            | Self::AtCall { error, .. }
            | Self::WithProviderTypeWarnings { error, .. } => error.root_cause(),
            error @ (Self::Multiple(_)
            | Self::NotFound(_)
            | Self::CircularImport(_)
            | Self::MissingArgument { .. }
            | Self::InvalidArgumentType { .. }
            | Self::BareStructuralHandleArgument { .. }
            | Self::ArgumentValueAccess { .. }
            | Self::DroppedConditionalBinding { .. }
            | Self::UnexpandedModuleTemplate { .. }
            | Self::ReferenceType(_)
            | Self::AnalysisInvariant(_)
            | Self::ReportedExpression(_)
            | Self::TypeResolution(_)
            | Self::Io(_)
            | Self::Parse(_)
            | Self::ParseInFile { .. }
            | Self::UnknownArgument { .. }
            | Self::UnknownModule(_)
            | Self::ProviderInModule
            | Self::StateBlockInModule
            | Self::BackendInModule
            | Self::UpstreamStateInModule
            | Self::ExportsInModule
            | Self::Constraint(_)
            | Self::NotADirectory { .. }) => error,
        }
    }

    /// Render paths owned by an imported module relative to the root
    /// configuration directory. The resolver may receive an absolute root
    /// (notably from the LSP) or `.` (from the CLI); diagnostics should expose
    /// the same stable, project-relative path in either case.
    pub fn display_relative_to(&self, root: &Path) -> String {
        match self {
            Self::WithProviderTypeWarnings { error, warnings } => format!(
                "{}\n{}",
                error.display_relative_to(root),
                render_provider_type_warnings(warnings)
            ),
            Self::Multiple(errors) => errors
                .iter()
                .map(|error| error.display_relative_to(root))
                .collect::<Vec<_>>()
                .join("\n"),
            Self::AtCall { call, error } if error.is_deferred_for_body_rejection() => format!(
                "module call in {} at line {}: {}",
                display_source_path_relative_to(call.source_file(), root),
                call.call_span().start_line(),
                error.display_relative_to(root),
            ),
            Self::OwnedByCalls { calls, error }
                if !calls.is_empty() && error.is_deferred_for_body_rejection() =>
            {
                let owners = calls
                    .iter()
                    .map(|call| {
                        format!(
                            "{} at line {}",
                            display_source_path_relative_to(call.source_file(), root),
                            call.call_span().start_line(),
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "module call in {owners}: {}",
                    error.display_relative_to(root)
                )
            }
            Self::OwnedByCalls { calls: _, error } | Self::AtCall { call: _, error } => {
                error.display_relative_to(root)
            }
            Self::BareStructuralHandleArgument {
                module,
                argument,
                source_path,
                line,
                message,
            } => format!(
                "module call '{module}' argument '{argument}' in {} at line {line}: {message}",
                display_source_path_relative_to(Path::new(source_path), root),
            ),
            Self::ArgumentValueAccess {
                module,
                source_path,
                line,
                diagnostic,
            } => format!(
                "module '{module}' ({}) at line {line}: {}",
                display_source_path_relative_to(Path::new(source_path), root),
                diagnostic.detail(),
            ),
            Self::DroppedConditionalBinding {
                binding,
                condition,
                source_path,
                line,
            } => format!(
                "binding '{binding}' is defined only in a dropped branch of condition `{condition}` in {} at line {line}",
                display_source_path_relative_to(source_path, root),
            ),
            Self::UnexpandedModuleTemplate { context } => format!(
                "cannot publish a reusable module template with an unresolved argument-dependent `if` at {context}; instantiate the module with concrete arguments before plan or apply"
            ),
            Self::Parse(error) => match error.layer() {
                ParseErrorLayer::Located { path, inner } => format!(
                    "Parse error in {}: {}",
                    display_source_path_relative_to(path, root),
                    display_parse_error_relative_to(inner, root),
                ),
                ParseErrorLayer::AtElement { .. }
                | ParseErrorLayer::DeferredForBodyTemplate { .. }
                | ParseErrorLayer::Leaf(_) => format!(
                    "Parse error: {}",
                    display_parse_error_relative_to(error, root)
                ),
            },
            Self::ParseInFile { path, error } => format!(
                "Parse error in {}: {}",
                display_source_path_relative_to(path, root),
                display_parse_error_relative_to(error, root),
            ),
            Self::AnalysisInvariant(error) => error.to_string(),
            Self::ReportedExpression(rejection) => {
                let diagnostic = rejection.finding();
                format!(
                    "{}:{}:{}: {}",
                    display_source_path_relative_to(diagnostic.location().file().path(), root),
                    diagnostic.location().span().start_line(),
                    diagnostic.location().span().start_column(),
                    diagnostic.detail()
                )
            }
            Self::TypeResolution(diagnostic) => format!(
                "{}:{}:{}: {}",
                display_source_path_relative_to(diagnostic.location().file().path(), root),
                diagnostic.location().span().start_line(),
                diagnostic.location().span().start_column(),
                diagnostic.detail()
            ),
            Self::NotFound(_)
            | Self::CircularImport(_)
            | Self::MissingArgument { .. }
            | Self::InvalidArgumentType { .. }
            | Self::ReferenceType(_)
            | Self::Io(_)
            | Self::UnknownArgument { .. }
            | Self::UnknownModule(_)
            | Self::ProviderInModule
            | Self::StateBlockInModule
            | Self::BackendInModule
            | Self::UpstreamStateInModule
            | Self::ExportsInModule
            | Self::Constraint(_)
            | Self::NotADirectory { .. } => self.to_string(),
        }
    }

    /// Project parse causes before adding resolver context. Context belongs
    /// only to parser messages; authored findings remain separate values.
    pub(crate) fn diagnostics(&self, relative_to: Option<&Path>) -> Vec<ParseDiagnostic> {
        let display_path = |path: &Path| {
            relative_to.map_or_else(
                || path.display().to_string(),
                |root| display_source_path_relative_to(path, root),
            )
        };
        let style = match relative_to {
            Some(_) => ParseDiagnosticStyle::ErrorChain { relative_to },
            None => ParseDiagnosticStyle::Display,
        };
        match self {
            Self::WithProviderTypeWarnings { error, warnings } => {
                map_parser_messages(error.diagnostics(relative_to), |message| {
                    format!("{message}\n{}", render_provider_type_warnings(warnings))
                })
            }
            Self::Multiple(errors) => {
                let mut findings = Vec::new();
                let mut messages = Vec::new();
                for diagnostic in errors
                    .iter()
                    .flat_map(|error| error.diagnostics(relative_to))
                {
                    match diagnostic {
                        ParseDiagnostic::Finding(finding) => {
                            findings.push(ParseDiagnostic::Finding(finding))
                        }
                        ParseDiagnostic::ProviderSecret(finding) => {
                            findings.push(ParseDiagnostic::ProviderSecret(finding))
                        }
                        ParseDiagnostic::Parser(parser) => messages.push(parser.into_parts().0),
                    }
                }
                if !messages.is_empty() {
                    findings.insert(
                        0,
                        ParseDiagnostic::Parser(ParserDiagnostic::new(
                            messages.join("\n"),
                            ParseDiagnosticLocation::Source {
                                file: None,
                                range: None,
                            },
                        )),
                    );
                }
                findings
            }
            Self::AtCall { call, error } => {
                let diagnostics = error.diagnostics(relative_to);
                if relative_to.is_some() && error.is_deferred_for_body_rejection() {
                    map_parser_messages(diagnostics, |message| {
                        format!(
                            "module call in {} at line {}: {message}",
                            display_path(call.source_file()),
                            call.call_span().start_line(),
                        )
                    })
                } else {
                    diagnostics
                }
            }
            Self::OwnedByCalls { calls, error } => {
                let diagnostics = error.diagnostics(relative_to);
                if relative_to.is_some()
                    && !calls.is_empty()
                    && error.is_deferred_for_body_rejection()
                {
                    let owners = calls
                        .iter()
                        .map(|call| {
                            format!(
                                "{} at line {}",
                                display_path(call.source_file()),
                                call.call_span().start_line(),
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    map_parser_messages(diagnostics, |message| {
                        format!("module call in {owners}: {message}")
                    })
                } else {
                    diagnostics
                }
            }
            Self::Parse(error) => match error.layer() {
                ParseErrorLayer::Located { path, inner } if relative_to.is_some() => {
                    map_parser_messages(inner.diagnostics(Some(path), style), |message| {
                        format!("Parse error in {}: {message}", display_path(path))
                    })
                }
                ParseErrorLayer::Located { .. }
                | ParseErrorLayer::AtElement { .. }
                | ParseErrorLayer::DeferredForBodyTemplate { .. }
                | ParseErrorLayer::Leaf(_) => {
                    map_parser_messages(error.diagnostics(error.source_file(), style), |message| {
                        format!("Parse error: {message}")
                    })
                }
            },
            Self::ParseInFile { path, error } => {
                map_parser_messages(error.diagnostics(Some(path), style), |message| {
                    format!("Parse error in {}: {message}", display_path(path))
                })
            }
            // The expression report owns publication. This error only prevents
            // the resolver from authorizing expansion of rejected input.
            Self::ReportedExpression(_) => Vec::new(),
            Self::AnalysisInvariant(_)
            | Self::NotFound(_)
            | Self::CircularImport(_)
            | Self::MissingArgument { .. }
            | Self::InvalidArgumentType { .. }
            | Self::BareStructuralHandleArgument { .. }
            | Self::ArgumentValueAccess { .. }
            | Self::DroppedConditionalBinding { .. }
            | Self::UnexpandedModuleTemplate { .. }
            | Self::ReferenceType(_)
            | Self::Io(_)
            | Self::TypeResolution(_)
            | Self::UnknownArgument { .. }
            | Self::UnknownModule(_)
            | Self::ProviderInModule
            | Self::StateBlockInModule
            | Self::BackendInModule
            | Self::UpstreamStateInModule
            | Self::ExportsInModule
            | Self::Constraint(_)
            | Self::NotADirectory { .. } => vec![ParseDiagnostic::Parser(ParserDiagnostic::new(
                relative_to.map_or_else(|| self.to_string(), |root| self.display_relative_to(root)),
                ParseDiagnosticLocation::Source {
                    file: None,
                    range: None,
                },
            ))],
        }
    }

    fn is_deferred_for_body_rejection(&self) -> bool {
        match self.root_cause() {
            Self::WithProviderTypeWarnings { error, .. } => error.is_deferred_for_body_rejection(),
            Self::Multiple(errors) => errors
                .iter()
                .all(ModuleError::is_deferred_for_body_rejection),
            Self::Parse(error) => parse_error_is_deferred_for_body_rejection(error),
            Self::ParseInFile { path: _, error } => {
                parse_error_is_deferred_for_body_rejection(error)
            }
            Self::OwnedByCalls { .. }
            | Self::AtCall { .. }
            | Self::NotFound(_)
            | Self::CircularImport(_)
            | Self::MissingArgument { .. }
            | Self::InvalidArgumentType { .. }
            | Self::BareStructuralHandleArgument { .. }
            | Self::ArgumentValueAccess { .. }
            | Self::DroppedConditionalBinding { .. }
            | Self::UnexpandedModuleTemplate { .. }
            | Self::ReferenceType(_)
            | Self::AnalysisInvariant(_)
            | Self::ReportedExpression(_)
            | Self::TypeResolution(_)
            | Self::Io(_)
            | Self::UnknownArgument { .. }
            | Self::UnknownModule(_)
            | Self::ProviderInModule
            | Self::StateBlockInModule
            | Self::BackendInModule
            | Self::UpstreamStateInModule
            | Self::ExportsInModule
            | Self::Constraint(_)
            | Self::NotADirectory { .. } => false,
        }
    }
}

fn map_parser_messages(
    mut diagnostics: Vec<ParseDiagnostic>,
    map: impl Fn(&str) -> String,
) -> Vec<ParseDiagnostic> {
    for diagnostic in &mut diagnostics {
        match diagnostic {
            ParseDiagnostic::Finding(_) | ParseDiagnostic::ProviderSecret(_) => {}
            ParseDiagnostic::Parser(parser) => parser.map_message(&map),
        }
    }
    diagnostics
}

fn render_provider_type_warnings(warnings: &[crate::parser::ParseWarning]) -> String {
    warnings
        .iter()
        .map(|warning| {
            format!(
                "warning: {}:{}: {}",
                warning.file.as_deref().unwrap_or("<module>"),
                warning.line,
                warning.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_error_is_deferred_for_body_rejection(error: &ParseError) -> bool {
    match error.layer() {
        ParseErrorLayer::Located { inner, .. } | ParseErrorLayer::AtElement { inner, .. } => {
            parse_error_is_deferred_for_body_rejection(inner)
        }
        ParseErrorLayer::DeferredForBodyTemplate { .. } => false,
        ParseErrorLayer::Leaf(leaf) => match leaf {
            ParseErrorLeaf::DeferredForBodyUnsupported(_)
            | ParseErrorLeaf::UndefinedDeferredIterable { .. } => true,
            ParseErrorLeaf::ProviderSecret(_)
            | ParseErrorLeaf::RetainedEvidence(_)
            | ParseErrorLeaf::ProviderFunction { .. }
            | ParseErrorLeaf::InsideSecret { .. }
            | ParseErrorLeaf::SecretInConstraint { .. }
            | ParseErrorLeaf::InterpolationInConstraintString { .. }
            | ParseErrorLeaf::UnavailableSecret(_)
            | ParseErrorLeaf::ValueWalk(_)
            | ParseErrorLeaf::ProtectedFile(_)
            | ParseErrorLeaf::Syntax(_)
            | ParseErrorLeaf::KeywordAsName { .. }
            | ParseErrorLeaf::RequireOutsideArguments { .. }
            | ParseErrorLeaf::InvalidExpression { .. }
            | ParseErrorLeaf::ForKey(_)
            | ParseErrorLeaf::ValueKeyedSubscript { .. }
            | ParseErrorLeaf::ForIterableShape { .. }
            | ParseErrorLeaf::InvalidAuthoredExpression { .. }
            | ParseErrorLeaf::Evaluation { .. }
            | ParseErrorLeaf::InvalidFloatLiteral { .. }
            | ParseErrorLeaf::IntegerArithmetic { .. }
            | ParseErrorLeaf::UnboundLoopRead { .. }
            | ParseErrorLeaf::UnresolvedDeclarationType { .. }
            | ParseErrorLeaf::UnknownFunction { .. }
            | ParseErrorLeaf::ReservedResourceAttribute { .. }
            | ParseErrorLeaf::BackendValueNotKnown(_)
            | ParseErrorLeaf::SecretDerivedBackendAttribute { .. }
            | ParseErrorLeaf::InterpolationNotAllowedInLiteralString { .. }
            | ParseErrorLeaf::InvalidResourceIdentity { .. }
            | ParseErrorLeaf::InvalidResourceType(_)
            | ParseErrorLeaf::DuplicateBinding { .. }
            | ParseErrorLeaf::UndefinedIdentifier { .. }
            | ParseErrorLeaf::InternalError { .. }
            | ParseErrorLeaf::RecursiveFunction(_)
            | ParseErrorLeaf::CyclicLetBinding { .. }
            | ParseErrorLeaf::UserFunctionError(_) => false,
        },
    }
}

fn display_parse_error_relative_to(error: &ParseError, root: &Path) -> String {
    match error.layer() {
        ParseErrorLayer::AtElement { finding, inner } => {
            let location = finding.location();
            let span = location.span();
            format!(
                "{}:{}:{}: {}",
                display_source_path_relative_to(location.file().path(), root),
                span.start_line(),
                span.start_column(),
                display_parse_error_relative_to(inner, root)
            )
        }
        ParseErrorLayer::Located { path, inner } => format!(
            "{}: {}",
            display_source_path_relative_to(path, root),
            display_parse_error_relative_to(inner, root),
        ),
        ParseErrorLayer::DeferredForBodyTemplate { .. } | ParseErrorLayer::Leaf(_) => {
            crate::executor::render_error_chain(error)
        }
    }
}

fn display_source_path_relative_to(path: &Path, root: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative.display().to_string()
}

impl From<crate::resource::SecretInPublicPosition> for ModuleError {
    fn from(error: crate::resource::SecretInPublicPosition) -> Self {
        Self::Parse(error.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ProviderContext;

    #[test]
    fn parse_error_diagnostic_projection_preserves_public_module_context() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::parse_file(
            "let child = use { source = './child' }\nchild {}\n",
            Path::new("/project/main.crn"),
            &context,
        )
        .unwrap();
        let location = parsed.module_calls[0].id().module_name_location().clone();
        let error = ModuleError::AtCall {
            call: parsed.module_calls[0].id().clone(),
            error: Box::new(
                ModuleError::from_errors(vec![
                    ModuleError::ParseInFile {
                        path: "/project/child/main.crn".into(),
                        error: Box::new(ParseError::AtElement(Box::new(
                            crate::parser::Located::new(
                                location,
                                ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
                                    line: 2,
                                    message: "public failure".into(),
                                }),
                            ),
                        ))),
                    },
                    ModuleError::NotFound("other".into()),
                ])
                .unwrap(),
            ),
        };
        for root in [None, Some(Path::new("/project"))] {
            let diagnostics = error.diagnostics(root);
            assert_eq!(diagnostics.len(), 1);
            let expected =
                root.map_or_else(|| error.to_string(), |root| error.display_relative_to(root));
            match &diagnostics[0] {
                crate::parser::ParseDiagnostic::Parser(parser) => {
                    assert_eq!(parser.message(), expected)
                }
                crate::parser::ParseDiagnostic::Finding(finding) => {
                    panic!("public module error became a finding: {finding:?}")
                }
                crate::parser::ParseDiagnostic::ProviderSecret(finding) => {
                    panic!("public module error became a provider secret finding: {finding:?}")
                }
            }
        }
    }

    #[test]
    fn secret_module_diagnostics_separate_findings_from_public_failures() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let error = crate::parser::parse_file(
            "let first = secret('private')\nlet second = secret('private')\n",
            Path::new("/project/child/main.crn"),
            &context,
        )
        .unwrap_err();
        let expected = error.secret_position_report().unwrap().findings().to_vec();
        let error = ModuleError::from_errors(vec![
            ModuleError::ParseInFile {
                path: "/project/child/main.crn".into(),
                error: Box::new(error),
            },
            ModuleError::NotFound("other".into()),
        ])
        .unwrap();
        let mut findings = Vec::new();
        let mut messages = Vec::new();
        for diagnostic in error.diagnostics(Some(Path::new("/project"))) {
            match diagnostic {
                crate::parser::ParseDiagnostic::Finding(finding) => findings.push(finding),
                crate::parser::ParseDiagnostic::ProviderSecret(finding) => {
                    panic!("unexpected provider secret finding: {finding:?}")
                }
                crate::parser::ParseDiagnostic::Parser(parser) => {
                    messages.push(parser.message().to_owned())
                }
            }
        }
        assert_eq!(findings, expected);
        assert_eq!(messages, ["Module not found: other"]);
    }

    #[test]
    fn module_errors_stay_below_clippy_large_error_threshold() {
        let size = size_of::<ModuleError>();
        println!("ModuleError: {size} bytes");
        assert!(size < 128, "ModuleError is {size} bytes");
    }

    #[test]
    fn spanned_generic_undefined_identifier_is_not_a_deferred_for_rejection() {
        let parsed = crate::parser::parse_file(
            "let child = use { source = './child' }\nchild {}\n",
            Path::new("main.crn"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .expect("module-call fixture parses");
        let call = parsed.module_calls[0].clone();
        let error = ParseError::undefined_identifier_at(
            "missing".to_string(),
            2,
            Vec::new(),
            Some(call.source_span()),
        );
        let rendered = ModuleError::Parse(error)
            .with_failing_call(call.id().clone())
            .display_relative_to(Path::new("."));

        assert!(
            !rendered.starts_with("module call in "),
            "a source span does not make a generic undefined identifier a deferred-for body rejection: {rendered}",
        );
    }
}
