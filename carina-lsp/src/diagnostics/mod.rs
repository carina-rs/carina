#[cfg(feature = "test-utils")]
use crate::admission_coverage::{
    self as replay_coverage, ExpandedDeclineReason, Path as AdmissionPath,
};

mod buffer;
mod checks;
mod validation;

#[cfg(test)]
mod tests;

#[cfg(test)]
use indexmap::IndexMap;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tower_lsp::lsp_types::{Diagnostic, DiagnosticSeverity, Position, Range};

use crate::document::DiagnosticDocument as Document;
use crate::position;
use carina_core::identifier::{
    CanonicalAttributeValues, CanonicalResource, PrefixCanonicalized, ResourceProjection,
    canonicalize_file_prefixes,
};
use carina_core::parser::{ParseError, ParseErrorLeaf, ProviderConfig, SourceSpan, WarningKind};
use carina_core::paths::PathIdentity;
use carina_core::provider::{
    HostErrorCause, LoadedProviderSnapshot, ProviderFactory, SuspendedValidationId,
};
use carina_core::resource::{
    AbsoluteBindingAddress, BindingAddress, ConcreteValue, ParserPlaceholder, RelativeBindingName,
    Value as GenericValue,
};
use carina_core::schema::{SchemaRegistry, TypeError};
#[cfg(test)]
use carina_core::validation::admission::attributes::uses_resource_attribute_admission;
use carina_core::validation::admission::attributes::{
    ClassificationDiagnostics, ResourceAttributeInputs, ValidationEvaluation,
};
use carina_core::validation::{DeferredAccessTypeError, merge_function_promise_diagnostics};

#[derive(Debug)]
enum OrdinaryDiagnostic {
    Visible(Box<Diagnostic>),
}
impl OrdinaryDiagnostic {
    fn visible(diagnostic: Diagnostic) -> Self {
        Self::Visible(Box::new(diagnostic))
    }
}
impl std::fmt::Display for OrdinaryDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Visible(diagnostic) => f.write_str(&diagnostic.message),
        }
    }
}
impl carina_core::validation::ValidationClientError for OrdinaryDiagnostic {
    fn kind(&self) -> carina_core::validation::ClientFindingKind {
        use carina_core::validation::ClientFindingKind;
        match self {
            Self::Visible(diagnostic) => match diagnostic.severity {
                None => ClientFindingKind::Error,
                Some(severity) => {
                    if severity == DiagnosticSeverity::ERROR {
                        ClientFindingKind::Error
                    } else {
                        ClientFindingKind::Notice
                    }
                }
            },
        }
    }
}

#[cfg(test)]
type Value = GenericValue<ParserPlaceholder, RelativeBindingName>;

fn select_admission_inputs<X, D, B: BindingAddress>(
    resource: &CanonicalResource<'_, X, D, B>,
    values: &CanonicalAttributeValues<ParserPlaceholder, B>,
    report: &carina_core::parser::retained::SlotAdmissionReport<'_, B>,
    prechecks: carina_core::validation::admission::attributes::SlotPrechecks<'_>,
) -> ResourceAttributeInputs<B>
where
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    let resolved = ResourceAttributeInputs::from_resolved(resource, values, report);
    #[cfg(feature = "test-utils")]
    let resolved = resolved.inspect_err(|_| replay_coverage::resolved_inputs_fell_back());
    resolved
        .unwrap_or_else(|_| {
            ResourceAttributeInputs::from_report_with_evidence(
                resource,
                values,
                report,
                carina_core::parser::retained::NoAuthoredEvidence::for_resource(resource),
            )
        })
        .with_prechecks(prechecks)
}

type ExpandedAnalysis<'a> = carina_core::parser::AnalysisTree<
    'a,
    ParserPlaceholder,
    ParserPlaceholder,
    carina_core::parser::ResolvedDeferredForPhase<
        ParserPlaceholder,
        ParserPlaceholder,
        AbsoluteBindingAddress,
    >,
    AbsoluteBindingAddress,
>;
type ExpandedResource<'a> = CanonicalResource<
    'a,
    carina_core::parser::ParsedExportParam<ParserPlaceholder, AbsoluteBindingAddress>,
    carina_core::parser::ResolvedDeferredForPhase<
        ParserPlaceholder,
        ParserPlaceholder,
        AbsoluteBindingAddress,
    >,
    AbsoluteBindingAddress,
>;
type RootAnalysis<'a> = carina_core::parser::AnalysisTree<
    'a,
    ParserPlaceholder,
    ParserPlaceholder,
    carina_core::parser::ParsedDeferredForPhase<ParserPlaceholder, AbsoluteBindingAddress>,
    AbsoluteBindingAddress,
>;

/// Seal each input at the parse/expansion boundary before dependent checks run.
fn analysis_tree<'a, E, D, B: BindingAddress>(
    doc: &Document,
    parsed: &'a carina_core::parser::File<E, ParserPlaceholder, ParserPlaceholder, D, B>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<carina_core::parser::AnalysisTree<'a, ParserPlaceholder, ParserPlaceholder, D, B, E>>
where
    E: carina_core::parser::ExportParamLike<ParserPlaceholder, B>,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    match carina_core::parser::AnalysisTree::try_from_file(parsed) {
        Ok(tree) => Some(tree),
        Err(error) => {
            let diagnostic = render_analysis_invariant(doc, &error);
            if let Some(diagnostic) = diagnostic
                && !diagnostics.contains(&diagnostic)
            {
                diagnostics.push(diagnostic);
            }
            None
        }
    }
}

fn analysis_result<T>(
    doc: &Document,
    result: Result<T, carina_core::parser::AnalysisTreeError>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            if let Some(diagnostic) = render_analysis_invariant(doc, &error)
                && !diagnostics.contains(&diagnostic)
            {
                diagnostics.push(diagnostic);
            }
            None
        }
    }
}

fn semantic_tree_for_values<'f>(
    file: &'f carina_core::parser::ParsedFile,
) -> Option<carina_core::parser::AnalysisTree<'f>> {
    // Main treats this optional value view as unavailable on analysis failure;
    // the primary document/directory checks already own visible diagnostics.
    carina_core::parser::AnalysisTree::try_from_file(file).ok()
}

fn projection_or_diagnostic<B: BindingAddress>(
    doc: &Document,
    id: &carina_core::resource::ResourceId,
    location: &carina_core::parser::DeclarationLocation,
    projection: ResourceProjection<B>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<carina_core::identifier::MatchedResourceProjection<B>> {
    admission_or_diagnostic(
        doc,
        location,
        match projection {
            ResourceProjection::Matched(projection) => Ok(Some(projection)),
            ResourceProjection::NoMatch | ResourceProjection::Ambiguous => {
                Err(carina_core::parser::retained::MissingEvidence::for_resource(id))
            }
        },
        diagnostics,
    )
}

fn select_resource_projection<X, D>(
    owner: &CanonicalResource<'_, X, D, RelativeBindingName>,
    semantic: Option<&carina_core::parser::AnalysisTree<'_>>,
    authored: &carina_core::parser::AnalysisTree<'_>,
) -> (ResourceProjection<RelativeBindingName>, bool)
where
    D: carina_core::parser::DeferredForPhaseTraversal<
            ParserPlaceholder,
            ParserPlaceholder,
            RelativeBindingName,
        >,
{
    match semantic.map(|source| owner.project_values(source)) {
        Some(ResourceProjection::Matched(projection)) => {
            (ResourceProjection::Matched(projection), true)
        }
        // A duplicate source occurrence cannot be repaired by choosing a
        // different view. Existing parser/declaration checks own its findings.
        Some(ResourceProjection::Ambiguous) => (ResourceProjection::Ambiguous, false),
        // Main used the buffer's values when the per-file semantic view was
        // unavailable or had no corresponding resource. Never use merged values.
        Some(ResourceProjection::NoMatch) | None => (owner.project_values(authored), false),
    }
}

fn render_analysis_invariant(
    doc: &Document,
    error: &carina_core::parser::AnalysisTreeError,
) -> Option<Diagnostic> {
    let message = error.to_string();
    match error.diagnostic() {
        carina_core::parser::AnalysisTreeDiagnostic::Located(finding) => {
            render_merged(doc, &finding, DiagnosticSeverity::ERROR, message)
        }
        carina_core::parser::AnalysisTreeDiagnostic::File(finding) => {
            render_merged(doc, &finding, DiagnosticSeverity::ERROR, message)
        }
        carina_core::parser::AnalysisTreeDiagnostic::Directory(finding) => {
            render_merged(doc, &finding, DiagnosticSeverity::ERROR, message)
        }
    }
}

fn render_analysis_resolution_error(
    doc: &Document,
    error: &carina_core::parser::AnalysisResolutionError,
) -> Vec<Diagnostic> {
    match error {
        carina_core::parser::AnalysisResolutionError::Invariant(error) => {
            render_analysis_invariant(doc, error).into_iter().collect()
        }
        carina_core::parser::AnalysisResolutionError::Diagnostic(finding) => finding
            .detail()
            .diagnostics(
                Some(finding.location().file().path()),
                carina_core::parser::ParseDiagnosticStyle::Display,
            )
            .into_iter()
            .filter_map(|diagnostic| {
                use carina_core::parser::{ParseDiagnostic, ParseDiagnosticLocation};
                let diagnostic = match diagnostic {
                    ParseDiagnostic::Finding(finding) => ParseDiagnostic::Finding(finding),
                    ParseDiagnostic::ProviderSecret(finding) => {
                        ParseDiagnostic::ProviderSecret(finding)
                    }
                    ParseDiagnostic::Parser(mut parser) => {
                        parser.set_location(ParseDiagnosticLocation::Authored(
                            finding.location().clone(),
                        ));
                        ParseDiagnostic::Parser(parser)
                    }
                };
                buffer::render_parse_diagnostic(doc, diagnostic)
            })
            .collect(),
    }
}

fn parser_span_range(doc: &Document, span: SourceSpan) -> Option<Range> {
    // SourceSpan records parser-owned Unicode-scalar columns. Convert those
    // columns to UTF-16, including when a source view uses multibyte whitespace.
    let position = |line: usize, column: usize| {
        let line = u32::try_from(line.checked_sub(1)?).ok()?;
        let column = column.checked_sub(1)?;
        (column <= doc.line_scalar_len(line)?).then(|| {
            Position::new(
                line,
                doc.scalar_utf16_column(line, column)
                    .expect("line was checked"),
            )
        })
    };
    Some(Range {
        start: position(span.start_line(), span.start_column())?,
        end: position(span.end_line(), span.end_column())?,
    })
}

mod merged_findings {
    use carina_core::parser::{
        DeclarationLocation, DirectoryScoped, FileScoped, Located, SourceFileId,
    };

    pub(super) enum Scope<'a> {
        Located(&'a DeclarationLocation),
        File(&'a SourceFileId),
        Directory,
    }

    // Consumers cannot implement this trait for an unowned diagnostic type.
    mod sealed {
        pub trait Sealed {}
        impl<D> Sealed for carina_core::parser::Located<D> {}
        impl<D> Sealed for carina_core::parser::FileScoped<D> {}
        impl<D> Sealed for carina_core::parser::DirectoryScoped<D> {}
    }
    pub(super) trait Finding: sealed::Sealed {
        fn scope(&self) -> Scope<'_>;
    }
    impl<D> Finding for Located<D> {
        fn scope(&self) -> Scope<'_> {
            Scope::Located(self.location())
        }
    }
    impl<D> Finding for FileScoped<D> {
        fn scope(&self) -> Scope<'_> {
            Scope::File(self.file())
        }
    }
    impl<D> Finding for DirectoryScoped<D> {
        fn scope(&self) -> Scope<'_> {
            Scope::Directory
        }
    }
}
use merged_findings::{Finding as MergedFinding, Scope as MergedScope};

/// DirectoryScoped findings appear at each buffer's start because they have no owning declaration or file.
fn render_merged<F: MergedFinding>(
    doc: &Document,
    finding: &F,
    severity: DiagnosticSeverity,
    message: String,
) -> Option<Diagnostic> {
    let range = match finding.scope() {
        MergedScope::Located(location) => {
            if location.file().path() != doc.source_file() {
                return None;
            }
            let Some(range) = parser_span_range(doc, location.span()) else {
                log::debug!(
                    "dropping diagnostic with unmappable span in {}: {:?}",
                    doc.source_file().display(),
                    location.span()
                );
                return None;
            };
            range
        }
        MergedScope::File(file) => {
            if file.path() != doc.source_file() {
                return None;
            }
            Range::default()
        }
        MergedScope::Directory => Range::default(),
    };
    Some(Diagnostic {
        range,
        severity: Some(severity),
        source: Some("carina".to_string()),
        message,
        ..Default::default()
    })
}

fn analyzed_position(source: &str, line: usize, column: usize) -> Option<Position> {
    let line = line.checked_sub(1)?;
    let column = column.checked_sub(1)?;
    let text = source.lines().nth(line)?;
    Some(Position::new(
        u32::try_from(line).ok()?,
        position::char_offset_to_utf16_offset(text, column),
    ))
}

fn analyzed_range(
    location: &carina_core::parser::DeclarationLocation,
    open_sources: &[(PathBuf, Arc<str>)],
    analyzed_sources: &carina_core::config_loader::SourceOverrides,
) -> Option<Range> {
    let identity = PathIdentity::new(location.file().path());
    let source = analyzed_sources.analyzed_source(location.file().path())?;
    if open_sources
        .iter()
        .find(|(path, _)| PathIdentity::new(path) == identity)
        .is_some_and(|(_, buffer)| buffer.as_ref() != source.as_ref())
    {
        return None;
    }
    let span = location.span();
    Some(Range::new(
        analyzed_position(&source, span.start_line(), span.start_column())?,
        analyzed_position(&source, span.end_line(), span.end_column())?,
    ))
}

fn render_secret_use(
    doc: &Document,
    finding: &carina_core::validation::secret_uses::SecretUseFinding,
    open_sources: &[(PathBuf, Arc<str>)],
    analyzed_sources: &carina_core::config_loader::SourceOverrides,
) -> Option<(PathBuf, Diagnostic)> {
    render_authored_diagnostic(
        doc,
        finding.location(),
        finding.message().to_string(),
        Some(finding.code()),
        open_sources,
        analyzed_sources,
    )
}

fn render_authored_diagnostic(
    doc: &Document,
    authored: &carina_core::parser::DeclarationLocation,
    message: String,
    code: Option<&str>,
    open_sources: &[(PathBuf, Arc<str>)],
    analyzed_sources: &carina_core::config_loader::SourceOverrides,
) -> Option<(PathBuf, Diagnostic)> {
    let is_current =
        PathIdentity::new(authored.file().path()) == PathIdentity::new(doc.source_file());
    if !is_current
        && authored.file().path().parent().map(PathIdentity::new)
            == doc.source_file().parent().map(PathIdentity::new)
    {
        return None;
    }
    let mut diagnostic = if is_current {
        render_merged(
            doc,
            &carina_core::parser::Located::new(authored.clone(), ()),
            DiagnosticSeverity::ERROR,
            message,
        )?
    } else {
        Diagnostic {
            range: analyzed_range(authored, open_sources, analyzed_sources)?,
            severity: Some(DiagnosticSeverity::ERROR),
            source: Some("carina".into()),
            message,
            ..Default::default()
        }
    };
    diagnostic.code =
        code.map(|code| tower_lsp::lsp_types::NumberOrString::String(code.to_string()));
    Some((
        if is_current {
            doc.source_file()
        } else {
            authored.file().path()
        }
        .to_path_buf(),
        diagnostic,
    ))
}

fn same_diagnostic(left: &Diagnostic, right: &Diagnostic) -> bool {
    left.range == right.range && left.message == right.message && left.code == right.code
}

#[derive(Default)]
pub(crate) struct DocumentDiagnostics {
    pub(crate) documents: BTreeMap<PathBuf, Vec<AnalyzedDiagnostic>>,
    pub(crate) imported_directories: BTreeSet<PathIdentity>,
}

#[derive(Clone)]
pub(crate) struct AnalyzedDiagnostic {
    pub(crate) diagnostic: Diagnostic,
}

impl AnalyzedDiagnostic {
    pub(crate) fn same(&self, other: &Self) -> bool {
        self.diagnostic == other.diagnostic
    }
}

impl DocumentDiagnostics {
    fn into_documents(self) -> BTreeMap<PathBuf, Vec<Diagnostic>> {
        self.documents
            .into_iter()
            .map(|(path, diagnostics)| {
                (
                    path,
                    diagnostics
                        .into_iter()
                        .map(|finding| finding.diagnostic)
                        .collect(),
                )
            })
            .collect()
    }
}

/// Syntax errors can use coordinates only from this buffer's own parser.
/// A directory parse failure without a local syntax error remains file scoped.
fn render_parse(
    doc: &Document,
    finding: &carina_core::parser::FileScoped<&ParseError>,
    severity: DiagnosticSeverity,
    message: String,
) -> Vec<Diagnostic> {
    if finding.file().path() != doc.source_file() {
        return Vec::new();
    }
    use carina_core::parser::{ParseDiagnostic, ParseDiagnosticStyle};
    let local_range = doc.parse_error().and_then(|error| {
        error
            .diagnostics(Some(doc.source_file()), ParseDiagnosticStyle::EditorBuffer)
            .into_iter()
            .find_map(|diagnostic| match diagnostic {
                ParseDiagnostic::Finding(_) | ParseDiagnostic::ProviderSecret(_) => None,
                ParseDiagnostic::Parser(parser) => parser.location().range(),
            })
    });
    finding
        .detail()
        .diagnostics(Some(doc.source_file()), ParseDiagnosticStyle::EditorBuffer)
        .into_iter()
        .filter_map(|diagnostic| {
            let diagnostic = match diagnostic {
                ParseDiagnostic::Finding(finding) => ParseDiagnostic::Finding(finding),
                ParseDiagnostic::ProviderSecret(finding) => {
                    ParseDiagnostic::ProviderSecret(finding)
                }
                ParseDiagnostic::Parser(mut parser) => {
                    parser.set_source_range(local_range.clone());
                    parser.map_message(|_| message.clone());
                    ParseDiagnostic::Parser(parser)
                }
            };
            let mut diagnostic = buffer::render_parse_diagnostic(doc, diagnostic)?;
            diagnostic.severity = Some(severity);
            Some(diagnostic)
        })
        .collect()
}

fn render_module_call_findings(
    doc: &Document,
    findings: &[carina_core::validation::ModuleCallFinding],
) -> Vec<Diagnostic> {
    findings
        .iter()
        .flat_map(|finding| finding.diagnostics())
        .filter_map(|finding| {
            let mut diagnostic = render_merged(
                doc,
                &finding,
                DiagnosticSeverity::ERROR,
                finding.detail().message().to_string(),
            )?;
            if let Some(type_error) = finding.detail().message().type_error() {
                decorate_schema_diagnostic(&mut diagnostic, type_error);
            }
            Some(diagnostic)
        })
        .collect()
}

#[derive(Default)]
pub(super) struct ProviderValidationDeduplicator {
    suspended_inputs: Mutex<HashSet<(String, SuspendedValidationId)>>,
}

impl ProviderValidationDeduplicator {
    fn should_emit(&self, provider: &str, error: &carina_core::provider::HostError) -> bool {
        let Some(HostErrorCause::ValidationSuspended(input_id)) = error.detail().host_cause()
        else {
            return true;
        };
        self.suspended_inputs
            .lock()
            .expect("provider validation diagnostic lock must not be poisoned")
            .insert((provider.to_string(), input_id))
    }

    fn should_emit_type_error(&self, error: &TypeError) -> bool {
        let Some(HostErrorCause::ValidationSuspended(input_id)) = error.host_cause() else {
            return true;
        };
        self.suspended_inputs
            .lock()
            .expect("provider validation diagnostic lock must not be poisoned")
            .insert((
                error
                    .provider_name()
                    .as_deref()
                    .unwrap_or("<unknown>")
                    .to_string(),
                input_id,
            ))
    }
}

enum DiagnosticProviderContext {
    Loaded(carina_core::parser::LoadedProviderContext),
    Unloaded(Arc<carina_core::parser::ProviderContext>),
}

struct DiagnosticValidationInputs<'a> {
    binding_use_context: carina_core::validation::ValidationTypeContext<'a>,
    binding_index: carina_core::binding_index::BindingIndex<'a, RelativeBindingName>,
    binding_use_report: carina_core::validation::BindingUseReport,
    export_value_bindings:
        carina_core::binding_index::ResolvedBindings<ParserPlaceholder, RelativeBindingName>,
}

fn render_classification_diagnostics<D, B: BindingAddress>(
    doc: &Document,
    resource: &carina_core::parser::AnalysisResourceRef<
        '_,
        ParserPlaceholder,
        ParserPlaceholder,
        D,
        B,
    >,
    diagnostics: ClassificationDiagnostics<B>,
) -> Vec<Diagnostic>
where
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    diagnostics
        .0
        .into_iter()
        .filter_map(|(name, error)| {
            let finding = carina_core::parser::Located::new(
                resource
                    .attribute_value_location(&name, &carina_core::schema::FieldPath::new())
                    .clone(),
                error.to_string(),
            );
            render_merged(
                doc,
                &finding,
                DiagnosticSeverity::ERROR,
                finding.detail().clone(),
            )
        })
        .collect()
}

/// Expanded values and their binding authority stay in the absolute phase.
/// Authored values are used separately for source positions and lexical checks.
type ExpandedConfiguration<'a> = PrefixCanonicalized<
    'a,
    carina_core::parser::retained::JudgedFile<
        'a,
        carina_core::parser::ParsedExportParam<ParserPlaceholder, AbsoluteBindingAddress>,
        carina_core::parser::ResolvedDeferredForPhase<
            ParserPlaceholder,
            ParserPlaceholder,
            AbsoluteBindingAddress,
        >,
        AbsoluteBindingAddress,
    >,
>;
struct ExpandedDiagnosticValidationInputs<'a> {
    configuration: &'a ExpandedConfiguration<'a>,
    resources: Vec<&'a ExpandedResource<'a>>,
    binding_index: carina_core::binding_index::BindingIndex<'a, AbsoluteBindingAddress>,
}

impl<'a> ExpandedDiagnosticValidationInputs<'a> {
    #[cfg(test)]
    fn resource_admissions(
        &mut self,
        resource_id: &carina_core::resource::ResourceId,
        session: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<
        Option<carina_core::schema::ResourceValueValidation>,
        carina_core::parser::retained::MissingEvidence,
    > {
        let mut validation =
            carina_core::validation::ConversionValidation::<OrdinaryDiagnostic>::new(
                self.configuration.report(),
            );
        let resource = self
            .resources
            .iter()
            .copied()
            .find(|resource| resource.id() == resource_id);
        let Some(resource) = resource else {
            return Ok(None);
        };
        self.admit_owner(
            &mut validation,
            resource,
            carina_core::validation::admission::attributes::SlotPrechecks::Unreported,
            session,
        )
        .map(|outcome| {
            outcome.map(|outcome| {
                let (values, _prefixes_for_test) = outcome.values.into_parts();
                values
            })
        })
    }

    fn admit_owner<F: carina_core::validation::ValidationClientError>(
        &self,
        validation: &mut carina_core::validation::ConversionValidation<F>,
        resource: &ExpandedResource<'a>,
        prechecks: carina_core::validation::admission::attributes::SlotPrechecks<'_>,
        session: &dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<
        Option<
            carina_core::validation::admission::attributes::ResourceAdmissionOutcome<
                AbsoluteBindingAddress,
            >,
        >,
        carina_core::parser::retained::MissingEvidence,
    > {
        let slot_report = self.configuration.report().slot_admission()?;
        let Ok(inputs) = ResourceAttributeInputs::for_resource(resource, &slot_report) else {
            #[cfg(feature = "test-utils")]
            replay_coverage::declined(ExpandedDeclineReason::MissingReport);
            return Ok(None);
        };
        let inputs = inputs.with_prechecks(prechecks);
        let request =
            carina_core::validation::admission::attributes::ResourceAdmissionRequest::new(
                resource,
                resource.quoted_string_attrs(),
                inputs,
                ValidationEvaluation::expanded(),
                &self.binding_index,
                session,
            )?;
        #[cfg(feature = "test-utils")]
        replay_coverage::reached(AdmissionPath::Expanded);
        Ok(Some(validation.admit_resource(request)))
    }
}

// Admission can decline report selection, but missing evidence must be surfaced.
fn admission_or_diagnostic<T>(
    doc: &Document,
    location: &carina_core::parser::DeclarationLocation,
    outcome: Result<Option<T>, carina_core::parser::retained::MissingEvidence>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<T> {
    match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            diagnostics.extend(render_merged(
                doc,
                &carina_core::parser::Located::new(location.clone(), ()),
                DiagnosticSeverity::ERROR,
                error.to_string(),
            ));
            None
        }
    }
}

impl DiagnosticProviderContext {
    #[cfg(test)]
    fn loaded(&self) -> Option<&carina_core::parser::LoadedProviderContext> {
        match self {
            Self::Loaded(context) => Some(context),
            Self::Unloaded(_) => None,
        }
    }
}

impl std::ops::Deref for DiagnosticProviderContext {
    type Target = carina_core::parser::ProviderContext;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Loaded(context) => context.as_provider_context(),
            Self::Unloaded(context) => context,
        }
    }
}

/// Analysis findings are rendered from parser-owned locations. Raw coordinate
/// constructors are private to buffer syntax and style lint rendering.
///
/// ```compile_fail,E0432
/// use carina_lsp::diagnostics::carina_diagnostic;
/// use tower_lsp::lsp_types::DiagnosticSeverity;
/// let finding = carina_diagnostic(3, 7, 8, DiagnosticSeverity::ERROR, "finding".into());
/// ```
///
/// ```compile_fail,E0603
/// use carina_lsp::diagnostics::buffer::carina_diagnostic_range;
/// use tower_lsp::lsp_types::{DiagnosticSeverity, Range};
/// let finding = carina_diagnostic_range(Range::default(), DiagnosticSeverity::ERROR, "finding".into());
/// ```
///
/// Arithmetic findings cannot be rendered from file-free line/column spans.
///
/// ```compile_fail,E0432
/// use carina_lsp::diagnostics::integer_operator_range;
/// ```
pub struct DiagnosticEngine {
    schemas: Arc<SchemaRegistry>,
    loaded_providers: Option<Arc<LoadedProviderSnapshot>>,
    /// Declarations and directory that produced this engine's loaded snapshot.
    /// Ancestor, imported, and empty states cannot establish authority for a
    /// different directory when its declarations fail to parse.
    directory_providers: Option<DirectoryProviderDeclarations>,
    provider_names: Vec<String>,
    known_provider_names: HashSet<String>,
    factories: Arc<Vec<Box<dyn ProviderFactory>>>,
    configuration_factories: Vec<Box<dyn ProviderFactory>>,
    /// Providers that failed to load: name -> error reason.
    provider_errors: HashMap<String, String>,
    /// Cached provider context with custom type validators from schemas.
    provider_context: DiagnosticProviderContext,
}

struct DirectoryProviderDeclarations {
    directory: PathBuf,
    providers: Vec<carina_core::parser::ProviderLoadingConfig>,
}

struct LspTypeCheckSink<'a> {
    doc: &'a Document<'a>,
    diagnostics: Vec<Diagnostic>,
}
impl carina_core::validation::deferred_types::ProviderTypeCheckSink for LspTypeCheckSink<'_> {
    fn record(
        &mut self,
        diagnostic: carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic,
    ) {
        let (warning, severity, code) = match diagnostic {
                carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::Deferred(warning) => (warning, DiagnosticSeverity::WARNING, "providers_not_loaded"),
                carina_core::validation::deferred_types::ProviderTypeCheckDiagnostic::UnsettledLoadedCheck(error) => (error, DiagnosticSeverity::ERROR, "unsettled_provider_type_check"),
            };
        let diagnostic = match &warning {
            carina_core::validation::deferred_types::ProviderTypeCheckFinding::Declaration(
                finding,
            ) => render_merged(self.doc, finding, severity, warning.message.clone()),
            carina_core::validation::deferred_types::ProviderTypeCheckFinding::Directory(
                finding,
            ) => render_merged(self.doc, finding, severity, warning.message.clone()),
        };
        let Some(mut diagnostic) = diagnostic else {
            return;
        };
        diagnostic.code = Some(tower_lsp::lsp_types::NumberOrString::String(code.into()));
        self.diagnostics.push(diagnostic);
    }
}

/// Every root-directory consumer receives the same editor inputs. Imported
/// directories retain main's disk model and routed findings still require
/// their analyzed source to match any open module buffer.
fn directory_source_snapshot(
    doc: &Document,
    current_file_path: Option<&Path>,
    open_sources: &[(PathBuf, Arc<str>)],
) -> Result<
    carina_core::config_loader::SourceOverrides,
    carina_core::config_loader::SourceOverrideConflict,
> {
    let base = current_file_path
        .and_then(Path::parent)
        .and_then(|path| carina_core::paths::ResolvedPath::new(path).ok());
    let current = base.as_ref().and_then(|base| {
        base.join(current_file_path?.file_name()?)
            .ok()
            .map(|path| (path, doc.text()))
    });
    let directory = doc.source_file().parent().map(PathIdentity::new);
    let siblings = open_sources
        .iter()
        .filter(|(path, _)| base.is_some() && path.parent().map(PathIdentity::new) == directory)
        .filter(|(path, _)| path.as_path() != doc.source_file())
        .filter_map(|(path, source)| {
            carina_core::paths::ResolvedPath::new(path)
                .ok()
                .map(|path| (path, source.to_string()))
        });
    carina_core::config_loader::SourceOverrides::try_from_entries(
        current.into_iter().chain(siblings),
    )
    .map(carina_core::config_loader::SourceOverrides::tracking_reads)
}

pub(super) struct DiagnosticRun<'a> {
    engine: &'a DiagnosticEngine,
    provider_context: &'a dyn carina_core::validation::deferred_types::ProviderTypeCheckContext,
    open_sources: &'a [(PathBuf, Arc<str>)],
    source_snapshot: Option<&'a carina_core::config_loader::SourceOverrides>,
    analysis_sources: &'a RefCell<carina_core::config_loader::SourceOverrides>,
    routed_findings: &'a RefCell<BTreeMap<PathBuf, Vec<Diagnostic>>>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static ANALYZED_DOCUMENTS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

impl std::ops::Deref for DiagnosticRun<'_> {
    type Target = DiagnosticEngine;
    fn deref(&self) -> &Self::Target {
        self.engine
    }
}

impl carina_core::validation::BoundaryPromiseCapability for DiagnosticRun<'_> {}

impl DiagnosticRun<'_> {
    fn publication_key(&self, doc: &Document, file: &carina_core::parser::SourceFileId) -> PathBuf {
        let identity = PathIdentity::new(file.path());
        if identity == PathIdentity::new(doc.source_file()) {
            doc.source_file().to_path_buf()
        } else {
            self.open_sources
                .iter()
                .find(|(path, _)| PathIdentity::new(path) == identity)
                .map(|(path, _)| path.clone())
                .unwrap_or_else(|| file.diagnostic_path())
        }
    }

    /// One publication seam for deferred prefixes: use the authored key only,
    /// never a module-call projection. Non-prefix findings retain their routes.
    fn publish_deferred_prefixes(
        &self,
        doc: &Document,
        publication: carina_core::identifier::DeferredPrefixPublication<'_>,
        sources: &carina_core::config_loader::SourceOverrides,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let configuration_sources = self.analysis_sources.borrow();
        for finding in publication.findings() {
            let Some(location) = finding.location() else {
                continue;
            };
            let path = location.file().path();
            let is_current = PathIdentity::new(path) == PathIdentity::new(doc.source_file());
            let publication = self.publication_key(doc, location.file());
            let diagnostic = if path == doc.source_file() {
                render_merged(
                    doc,
                    &carina_core::parser::Located::new(location.clone(), ()),
                    DiagnosticSeverity::ERROR,
                    finding.diagnostic_message(),
                )
            } else {
                analyzed_range(location, self.open_sources, &configuration_sources)
                    .or_else(|| analyzed_range(location, self.open_sources, sources))
                    .map(|range| Diagnostic {
                        range,
                        severity: Some(DiagnosticSeverity::ERROR),
                        source: Some("carina".into()),
                        message: finding.diagnostic_message(),
                        ..Default::default()
                    })
            };
            if let Some(diagnostic) = diagnostic {
                if is_current {
                    if !diagnostics.contains(&diagnostic) {
                        diagnostics.push(diagnostic);
                    }
                } else {
                    let mut routed = self.routed_findings.borrow_mut();
                    let entries = routed.entry(publication).or_default();
                    if !entries.contains(&diagnostic) {
                        entries.push(diagnostic);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn resolve_diagnostic_upstream_exports<D, B: BindingAddress>(
        &self,
        base: &carina_core::paths::ResolvedPath,
        tree: &carina_core::parser::AnalysisTree<'_, ParserPlaceholder, ParserPlaceholder, D, B>,
        overrides: &carina_core::config_loader::SourceOverrides,
    ) -> Result<
        (
            carina_core::upstream_exports::UpstreamExports<B>,
            Vec<
                carina_core::parser::Located<carina_core::upstream_exports::UpstreamResolveFailure>,
            >,
        ),
        carina_core::parser::AnalysisTreeError,
    >
    where
        D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        carina_core::upstream_exports::resolve_upstream_exports_report_with_overrides(
            base,
            tree,
            self.provider_context,
            Some(&self.schemas),
            overrides,
        )
    }

    fn validation_inputs<'a, D>(
        &'a self,
        configuration: &'a PrefixCanonicalized<
            '_,
            carina_core::parser::retained::JudgedFile<
                '_,
                carina_core::parser::ParsedExportParam,
                D,
                RelativeBindingName,
            >,
        >,
        upstream_exports: &'a carina_core::upstream_exports::UpstreamExports,
        module_signatures: &'a carina_core::module_resolver::ResolvedModuleSignatures,
    ) -> DiagnosticValidationInputs<'a>
    where
        D: carina_core::parser::DeferredForPhaseTraversal<
                ParserPlaceholder,
                ParserPlaceholder,
                RelativeBindingName,
            >,
    {
        let binding_input = configuration.parsed();
        let binding_index = binding_input.binding_index_in_session(
            Some(upstream_exports),
            module_signatures,
            self.provider_context,
        );

        let context =
            configuration.validation_context_in_session(self.provider_context, module_signatures);
        let binding_use_report = carina_core::validation::check_bare_binding_uses(&context);
        let export_value_bindings = binding_input.resolved_bindings();
        DiagnosticValidationInputs {
            binding_use_context: context,
            binding_index,
            binding_use_report,
            export_value_bindings,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_resource_admission<X, D, B: BindingAddress>(
        &self,
        doc: &Document,
        rref: &CanonicalResource<'_, X, D, B>,
        resource_attributes: &CanonicalAttributeValues<ParserPlaceholder, B>,
        evaluated_buffer_attributes: Option<&CanonicalAttributeValues<ParserPlaceholder, B>>,
        has_semantic_values: bool,
        authored_calls: &HashSet<String>,
        expression_report: &carina_core::parser::retained::ExpressionReport<B>,
        outcome: carina_core::validation::admission::attributes::ResourceAdmissionOutcome<B>,
        binding_error_sinks: &HashSet<(carina_core::resource::ResourceId, String)>,
        pending_resource_sinks: &HashSet<(carina_core::resource::ResourceId, String)>,
        provider_validation_deduplicator: &ProviderValidationDeduplicator,
        prior_diagnostics: &[Diagnostic],
        diagnostics: &mut Vec<Diagnostic>,
    ) where
        D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        let resource_id = rref.id();
        let resource_quoted_string_attrs = rref.quoted_string_attrs();
        let validated_schema = rref.resource_schema();
        let schema = validated_schema.as_schema();
        let bn_map = schema.block_name_map();
        let full_resource_type = format!("{}.{}", resource_id.provider, resource_id.resource_type);
        if schema.is_data_source()
            && rref.kind() != carina_core::parser::AnalysisItemKind::DataSource
        {
            let finding = carina_core::parser::Located::new(rref.type_location().clone(), ());
            diagnostics.extend(render_merged(doc, &finding, DiagnosticSeverity::ERROR, format!("{} is a data source and must be used with the `read` keyword:\n  let <name> = read {} {{ }}", full_resource_type, full_resource_type)));
        }
        for finding in rref.ignore_changes_findings(validated_schema.schema()) {
            diagnostics.extend(render_merged(
                doc,
                &finding,
                DiagnosticSeverity::ERROR,
                format!("{}: {}", resource_id, finding.detail()),
            ));
        }
        // The canonical-file publication seam reports all prefix findings once,
        // including owners outside this resource's per-document projection.
        let (mut value_validation, _prefixes_reported_by_file) = outcome.values.into_parts();
        diagnostics.extend(render_classification_diagnostics(
            doc,
            rref,
            outcome.classification_diagnostics,
        ));
        // Attribute rendering consumes its report entries. Preserve
        // core's diagnostic ownership before taking those entries.
        let resource_diagnostic_errors = value_validation
            .diagnostic_errors()
            .map(|(diagnostic, coverage)| (diagnostic.clone(), coverage))
            .collect::<Vec<_>>();
        let mut reported_attribute_diagnostics = HashSet::new();
        let retained_failures = resource_attributes
            .keys()
            .filter(|name| value_validation.is_retained_failure(name))
            .map(String::as_str)
            .collect::<HashSet<_>>();
        for (attr_name, authored_attr_value) in resource_attributes.iter() {
            let authored_has_function_call = authored_calls.contains(attr_name);
            let location =
                rref.attribute_value_location(attr_name, &carina_core::schema::FieldPath::new());
            let judged_expression = expression_report.expression(location);
            let judged_expression = match judged_expression {
                Ok(expression) => expression,
                Err(error) => {
                    let finding = carina_core::parser::Located::new(location.clone(), error);
                    diagnostics.extend(render_merged(
                        doc,
                        &finding,
                        DiagnosticSeverity::ERROR,
                        finding.detail().to_string(),
                    ));
                    continue;
                }
            };
            // Preserve main's two value views: admission uses the per-file
            // semantic projection, while call guidance can use the separately
            // evaluated buffer (including env()'s diagnostic sensitivity).
            let attr_value = if authored_has_function_call {
                has_semantic_values
                    .then_some(authored_attr_value)
                    .filter(|_| {
                        validated_schema
                            .effective_attribute_by_authored_name(attr_name)
                            .is_some_and(|attribute| {
                                let sink = carina_core::validation::expression_sink_type(
                                    attribute.field_type(),
                                    validated_schema.owner(),
                                    validated_schema.schema().as_schema().defs(),
                                );
                                let expression = judged_expression
                                    .for_sink(&sink, self.provider_context.catalog());
                                expression.is_single_string_construction()
                                    || expression.has_constructed_members()
                            })
                    })
                    .or_else(|| {
                        evaluated_buffer_attributes.and_then(|values| values.get(attr_name))
                    })
                    .unwrap_or(authored_attr_value)
            } else {
                authored_attr_value
            };
            let typecheck_value = if has_semantic_values {
                authored_attr_value
            } else {
                attr_value
            };
            // Resolve block_name to canonical attribute name
            let canonical_name = bn_map
                .get(attr_name)
                .map(|s| s.as_str())
                .unwrap_or(attr_name);

            // Check for mixed syntax: both block_name and canonical name present
            // Skip when block_name == canonical name (singular names like "statement")
            if let Some(canon) = bn_map.get(attr_name)
                && canon != attr_name
                && resource_attributes.contains_key(canon)
            {
                let finding = carina_core::parser::Located::new(
                    rref.attribute_key_location(attr_name).clone(),
                    format!(
                        "Cannot use both '{}' and '{}' (they refer to the same attribute)",
                        attr_name, canon,
                    ),
                );
                diagnostics.extend(render_merged(
                    doc,
                    &finding,
                    DiagnosticSeverity::ERROR,
                    finding.detail().clone(),
                ));
                continue;
            }

            // Core's resource validator owns unknown attributes and
            // their spelling suggestions. Nothing else applies here.
            if !schema.attributes().contains_key(canonical_name) {
                continue;
            }

            // Type validation
            if let Some(attr_schema) = schema.attributes().get(canonical_name) {
                let effective_attribute = validated_schema
                    .effective_attribute(canonical_name)
                    .expect("validated schema attributes must have effective views");
                let effective_type = effective_attribute.value_type();
                // The shared resource-level validator below owns read-only
                // assignments. Skip type and authoring guidance here so it
                // emits the single writability diagnostic, matching core.
                if effective_attribute.is_read_only() {
                    continue;
                }

                if binding_error_sinks.contains(&(resource_id.clone(), attr_name.clone())) {
                    continue;
                }

                let (attr_findings, symbolic) = value_validation
                    .take_attribute(attr_name)
                    .unwrap_or_default();
                // Admission owns the syntax verdict. Parser-owned
                // block keys supply the established guidance ranges.
                if matches!(
                    attr_findings.local_error(),
                    Some(TypeError::BlockSyntaxNotAllowed { .. })
                ) {
                    let search_name = attr_schema.block_name().unwrap_or(attr_name);
                    let mut reported_block_syntax = false;
                    for location in rref.attribute_block_keys(attr_name) {
                        reported_block_syntax = true;
                        let finding = carina_core::parser::Located::new(
                            location.clone(),
                            format!(
                                "'{}' cannot use block syntax; use map assignment: {} = {{ ... }}",
                                search_name, search_name,
                            ),
                        );
                        diagnostics.extend(render_merged(
                            doc,
                            &finding,
                            DiagnosticSeverity::ERROR,
                            finding.detail().clone(),
                        ));
                    }
                    if reported_block_syntax {
                        continue;
                    }
                }

                let assignment_value = judged_expression.assignment_value(typecheck_value);
                let has_exact_findings = symbolic.iter().any(|finding| !finding.covers_path());
                let mut handled_enum_diagnostic = false;
                if matches!(
                    effective_type.shape(),
                    carina_core::schema::Shape::Enum { .. }
                ) && let Some(diag) = build_enum_diagnostic(
                    attr_findings.local_error(),
                    attr_name,
                    resource_quoted_string_attrs.contains(attr_name),
                    doc,
                    rref,
                ) {
                    diagnostics.push(diag);
                    handled_enum_diagnostic = true;
                    reported_attribute_diagnostics.insert(canonical_name.to_string());
                    // Continue past the generic match: this attribute
                    // is already reported with the richer diagnostic.
                    if !has_exact_findings {
                        continue;
                    }
                }
                if !handled_enum_diagnostic && let Some(error) = attr_findings.local_error() {
                    let tagged = error.clone().with_attribute(attr_name);
                    if crate::code_action::enum_diagnostic_data_for_error(&tagged).is_some() {
                        let finding = carina_core::parser::Located::new(
                            rref.attribute_value_location(
                                attr_name,
                                &carina_core::schema::FieldPath::new(),
                            )
                            .clone(),
                            tagged,
                        );
                        if let Some(diagnostic) = render_schema_diagnostic(
                            doc,
                            &finding,
                            rref.replaceable_attribute_value(attr_name),
                        ) {
                            diagnostics.push(diagnostic);
                            reported_attribute_diagnostics.insert(canonical_name.to_string());
                        }
                        handled_enum_diagnostic = true;
                        if !has_exact_findings {
                            continue;
                        }
                    }
                }
                for finding in &symbolic {
                    let covers_path = finding.covers_path();
                    if handled_enum_diagnostic && covers_path {
                        continue;
                    }
                    let (path, diagnostic) = finding.diagnostic();
                    let error = diagnostic.error();
                    use carina_core::resource::SecretDiagnosticError;
                    use carina_core::validation::admission::AdmissionReferenceError;
                    let (severity, message) = match error {
                        TypeError::Reference { error, .. } => match error.as_ref() {
                            SecretDiagnosticError::Public(AdmissionReferenceError::Arithmetic(
                                finding,
                            )) => (DiagnosticSeverity::ERROR, finding.detail().to_string()),
                            SecretDiagnosticError::Public(AdmissionReferenceError::Computed(
                                error,
                            )) => (
                                match error {
                                    DeferredAccessTypeError::InvalidAccess { .. } => {
                                        DiagnosticSeverity::ERROR
                                    }
                                    DeferredAccessTypeError::TypeMismatch { .. } => {
                                        DiagnosticSeverity::WARNING
                                    }
                                },
                                finding.diagnostic_message(),
                            ),
                            // The reference existence pass owns these same findings.
                            SecretDiagnosticError::Public(
                                AdmissionReferenceError::UnknownBinding { .. }
                                | AdmissionReferenceError::Path(_)
                                | AdmissionReferenceError::ProtectedBinding
                                | AdmissionReferenceError::ProtectedAttribute,
                            ) => continue,
                            SecretDiagnosticError::Public(AdmissionReferenceError::Authored(
                                finding,
                            )) if finding.is_lookup_error() => continue,
                            SecretDiagnosticError::Public(
                                AdmissionReferenceError::ResourceHandle { reference, types },
                            ) => (
                                DiagnosticSeverity::WARNING,
                                format!("Type mismatch: {types} (from {reference})"),
                            ),
                            SecretDiagnosticError::Public(
                                AdmissionReferenceError::Resolution(_)
                                | AdmissionReferenceError::Authored(_),
                            )
                            | SecretDiagnosticError::InsideSecret => {
                                (DiagnosticSeverity::ERROR, error.to_string())
                            }
                        },
                        TypeError::TypeMismatch { types } => {
                            let message = validation::reference_mismatch_message(
                                assignment_value,
                                path,
                                attr_name,
                                types,
                            );
                            (DiagnosticSeverity::WARNING, message)
                        }
                        _ => (DiagnosticSeverity::WARNING, error.to_string()),
                    };
                    let located = match rref.locate_schema_diagnostic(diagnostic, |ordinary| {
                        if let TypeError::Reference { error, .. } = ordinary.error()
                            && let SecretDiagnosticError::Public(
                                AdmissionReferenceError::Arithmetic(finding),
                            ) = error.as_ref()
                        {
                            finding.location().clone()
                        } else {
                            rref.attribute_key_location(attr_name).clone()
                        }
                    }) {
                        Ok(located) => located,
                        Err(error) => {
                            diagnostics.extend(render_analysis_invariant(doc, &error));
                            continue;
                        }
                    };
                    let finding =
                        carina_core::parser::Located::new(located.location().clone(), message);
                    if let Some(diagnostic) =
                        render_merged(doc, &finding, severity, finding.detail().clone())
                    {
                        if !prior_diagnostics
                            .iter()
                            .chain(diagnostics.iter())
                            .any(|existing| {
                                existing.range == diagnostic.range
                                    && existing.message == diagnostic.message
                            })
                        {
                            diagnostics.push(diagnostic);
                        }
                        if covers_path {
                            reported_attribute_diagnostics.insert(canonical_name.to_string());
                        }
                    }
                }

                if handled_enum_diagnostic {
                    continue;
                }

                let container_findings = attr_findings.has_nested_findings()
                    || matches!(
                        attr_findings.structure(),
                        carina_core::schema::ValueStructure::List
                            | carina_core::schema::ValueStructure::Map
                    )
                    || matches!(
                        attr_findings.local_error(),
                        Some(
                            TypeError::ListItemError { .. }
                                | TypeError::MapValueError { .. }
                                | TypeError::StructFieldError { .. }
                        )
                    );
                if container_findings {
                    let findings = attr_findings
                        .into_diagnostic_findings(attr_name)
                        .into_iter()
                        .filter(|(path, diagnostic)| {
                            (!path.is_empty() || !authored_has_function_call)
                                && !validation::covered_by_symbolic_findings(
                                    path,
                                    diagnostic.error(),
                                    &symbolic,
                                )
                        })
                        .collect();
                    let (nested, reported_duplicate) =
                        self.render_container_findings(doc, rref, attr_name, findings);
                    if reported_duplicate {
                        reported_attribute_diagnostics.insert(canonical_name.to_string());
                    }
                    diagnostics.extend(nested);
                } else if !symbolic.iter().any(|finding| finding.covers_path()) {
                    let error = attr_findings.local_error();
                    let message = match error {
                        Some(TypeError::TypeMismatch { types }) => {
                            match (types.expected(), assignment_value) {
                                ("Bool", GenericValue::Concrete(ConcreteValue::String(_))) => {
                                    Some(format!(
                                        "Type mismatch: expected Bool, got {}. Use true or false.",
                                        carina_core::ValueDescription::of(attr_value)
                                    ))
                                }
                                ("Int", GenericValue::Concrete(ConcreteValue::String(_))) => {
                                    Some(format!(
                                        "Type mismatch: expected Int, got {}.",
                                        carina_core::ValueDescription::of(attr_value)
                                    ))
                                }
                                ("Float", GenericValue::Concrete(ConcreteValue::String(_))) => {
                                    Some(format!(
                                        "Type mismatch: expected Float, got {}.",
                                        carina_core::ValueDescription::of(attr_value)
                                    ))
                                }
                                _ => error
                                    .filter(|_| !authored_has_function_call)
                                    .map(ToString::to_string),
                            }
                        }
                        Some(
                            TypeError::InvalidEnumVariant { .. }
                            | TypeError::BindingShadowsEnumMember(_)
                            | TypeError::UnionStructMismatch { .. }
                            | TypeError::UnionAlternativesMismatch { .. }
                            | TypeError::BlockSyntaxNotAllowed { .. },
                        ) => error
                            .filter(|_| !authored_has_function_call)
                            .map(|error| error.clone().with_attribute(attr_name).to_string()),
                        _ => None,
                    };
                    if let Some(message) = message {
                        let finding = carina_core::parser::Located::new(
                            rref.attribute_key_location(attr_name).clone(),
                            message,
                        );
                        if let Some(diagnostic) = render_merged(
                            doc,
                            &finding,
                            DiagnosticSeverity::WARNING,
                            finding.detail().clone(),
                        ) {
                            diagnostics.push(diagnostic);
                            reported_attribute_diagnostics.insert(canonical_name.to_string());
                        }
                    }
                }
            }
        }

        // Render the report produced by the single owner-bound walk.
        {
            for (diagnostic, symbolic_coverage) in resource_diagnostic_errors {
                let error = diagnostic.error().clone();
                if error
                    .attribute_name()
                    .is_some_and(|name| retained_failures.contains(name))
                {
                    continue;
                }
                // Existence checks render lookup failures at their
                // reference tokens, even when admission emits none.
                if let TypeError::Reference { error, .. } = &error
                    && let carina_core::resource::SecretDiagnosticError::Public(error) = error.as_ref()
                    && match error {
                        carina_core::validation::admission::AdmissionReferenceError::UnknownBinding { .. }
                        | carina_core::validation::admission::AdmissionReferenceError::Path(_)
                        | carina_core::validation::admission::AdmissionReferenceError::ProtectedBinding
                        | carina_core::validation::admission::AdmissionReferenceError::ProtectedAttribute => true,
                        carina_core::validation::admission::AdmissionReferenceError::Authored(finding) => finding.is_lookup_error(),
                        _ => false,
                    }
                {
                    continue;
                }
                if let carina_core::schema::TypeError::MissingRequired { name } = &error
                    && pending_resource_sinks
                        .iter()
                        .any(|(pending_resource, authored_name)| {
                            pending_resource == resource_id
                                && bn_map
                                    .get(authored_name)
                                    .map(String::as_str)
                                    .unwrap_or(authored_name)
                                    == name
                        })
                {
                    continue;
                }
                if !provider_validation_deduplicator.should_emit_type_error(&error) {
                    continue;
                }
                // Skip errors that are already reported with precise positions
                // by the attribute-level checks above, including intrinsic secrets.
                if matches!(
                    &error,
                    carina_core::schema::TypeError::FieldGroupViolation { path, .. }
                        if !path.is_empty()
                ) {
                    continue;
                }
                // Statically evaluated expressions may first become known
                // in this pass. Suppress list refinements only when
                // the attribute pass emitted them.
                if is_duplicate_list_error(&error)
                    && error.attribute_name().is_some_and(|attribute| {
                        let canonical = bn_map
                            .get(attribute)
                            .map(String::as_str)
                            .unwrap_or(attribute);
                        reported_attribute_diagnostics.contains(canonical)
                    })
                {
                    continue;
                }
                if !is_duplicate_list_error(&error)
                    && matches!(
                        &error,
                        TypeError::BlockSyntaxNotAllowed { .. }
                            | TypeError::TypeMismatch { .. }
                            | TypeError::BindingShadowsEnumMember(_)
                            | TypeError::InvalidEnumVariant { .. }
                            | TypeError::UnknownStructField { .. }
                            | TypeError::UnionStructMismatch { .. }
                            | TypeError::UnionAlternativesMismatch { .. }
                            | TypeError::StructFieldError { .. }
                            | TypeError::ListItemError { .. }
                            | TypeError::MapValueError { .. }
                    )
                {
                    continue;
                }
                // The binding-use authority checks the resolved value,
                // including its destination member constraints. Its
                // diagnostic owns this sink even when the schema pass
                // sees a concrete local error instead of a reference.
                if error.attribute_name().is_some_and(|name| {
                    binding_error_sinks.contains(&(resource_id.clone(), name.to_string()))
                }) {
                    continue;
                }
                if symbolic_coverage.owns_finding()
                    || error
                        .attribute_name()
                        .is_some_and(|name| reported_attribute_diagnostics.contains(name))
                {
                    continue;
                }
                let finding = match rref.locate_schema_diagnostic(&diagnostic, |ordinary| {
                    let location = ordinary
                        .error()
                        .attribute_name()
                        .filter(|name| resource_attributes.contains_key(*name))
                        .map_or(rref.type_location(), |name| {
                            rref.attribute_key_location(name)
                        });
                    location.clone()
                }) {
                    Ok(finding) => finding,
                    Err(error) => {
                        diagnostics.extend(render_analysis_invariant(doc, &error));
                        continue;
                    }
                };
                diagnostics.extend(render_merged(
                    doc,
                    &finding,
                    DiagnosticSeverity::ERROR,
                    finding.detail().to_string(),
                ));
            }
        }

        // Lint: prefer block syntax for List<Struct> attributes
        diagnostics.extend(self.check_list_struct_syntax(doc, rref, validated_schema.schema()));
    }

    fn report_missing_resource_schema<D, B: BindingAddress>(
        &self,
        doc: &Document,
        syntax: &carina_core::parser::SyntaxInventory<B>,
        resource: &carina_core::parser::AnalysisResourceRef<
            '_,
            ParserPlaceholder,
            ParserPlaceholder,
            D,
            B,
        >,
        diagnostics: &mut Vec<Diagnostic>,
    ) where
        D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
    {
        let provider = &resource.id().provider;
        match syntax.provider_name_kind(&self.schemas, provider, &resource.id().resource_type) {
            // The shared retained-syntax judgement publishes the located role
            // error; a declared function is not an unknown resource type.
            carina_core::schema::ProviderNameKind::Function => return,
            carina_core::schema::ProviderNameKind::Resource
            | carina_core::schema::ProviderNameKind::Unknown => {}
        }
        #[cfg(feature = "test-utils")]
        replay_coverage::missing_schema(AdmissionPath::Relative, provider);
        let full = format!("{}.{}", provider, resource.id().resource_type);
        let (severity, message) = if let Some(reason) = self.provider_errors.get(provider) {
            (
                DiagnosticSeverity::INFORMATION,
                format!("Provider '{}' is not loaded: {}", provider, reason),
            )
        } else if self.known_provider_names.contains(provider) {
            (
                DiagnosticSeverity::ERROR,
                format!("Unknown resource type: {full}"),
            )
        } else if !self.provider_names.contains(&provider.to_string()) {
            (
                DiagnosticSeverity::ERROR,
                format!(
                    "Provider '{}' has no loaded schema for this file: no provider block for it was found in this file's configuration.",
                    provider
                ),
            )
        } else {
            (
                DiagnosticSeverity::WARNING,
                format!("No schema for {} — attribute validation skipped", full),
            )
        };
        diagnostics.extend(render_merged(
            doc,
            &carina_core::parser::Located::new(resource.type_location().clone(), ()),
            severity,
            message,
        ));
    }

    fn render_parse_diagnostics(
        &self,
        doc: &Document,
        findings: Vec<carina_core::parser::ParseDiagnostic>,
    ) -> Vec<Diagnostic> {
        use carina_core::parser::{ParseDiagnostic, ParseDiagnosticLocation, ParserDiagnostic};
        let authored = |location: &carina_core::parser::DeclarationLocation,
                        message: String,
                        code: Option<&str>| {
            let (path, diagnostic) = render_authored_diagnostic(
                doc,
                location,
                message,
                code,
                self.open_sources,
                &self.analysis_sources.borrow(),
            )?;
            if path == doc.source_file() {
                Some(diagnostic)
            } else {
                self.routed_findings
                    .borrow_mut()
                    .entry(path)
                    .or_default()
                    .push(diagnostic);
                None
            }
        };
        findings
            .into_iter()
            .filter_map(|finding| match finding {
                ParseDiagnostic::Finding(finding) => authored(
                    finding.location(),
                    finding.message().to_string(),
                    Some(finding.code()),
                ),
                ParseDiagnostic::ProviderSecret(finding) => authored(
                    finding.location(),
                    finding.message().into(),
                    Some(finding.code()),
                ),
                ParseDiagnostic::Parser(parser) => {
                    let (message, location) = parser.into_parts();
                    match location {
                        ParseDiagnosticLocation::Authored(location) => {
                            authored(&location, message, None)
                        }
                        location @ ParseDiagnosticLocation::Source { .. } => {
                            buffer::render_parse_diagnostic(
                                doc,
                                ParseDiagnostic::Parser(ParserDiagnostic::new(message, location)),
                            )
                        }
                    }
                }
            })
            .collect()
    }

    fn collect_diagnostics(
        &self,
        doc: &Document,
        current_file_path: Option<&Path>,
    ) -> Vec<Diagnostic> {
        if doc.parse_error().is_some_and(|error| {
            error.is_secret_position_failure() && !error.needs_directory_context()
        }) {
            return buffer::render_document_parse_errors(doc);
        }
        let mut conversion_validation: carina_core::validation::ConversionValidation<
            OrdinaryDiagnostic,
        > = match doc.parsed_buffer() {
            Some(source) => {
                carina_core::validation::ConversionValidation::for_editor_source(source)
            }
            None => carina_core::validation::ConversionValidation::for_parse_failure(
                doc.parse_error()
                    .expect("a document without a parse carries its parse failure"),
            ),
        };
        let ordinary =
            self.collect_diagnostics_in(doc, current_file_path, &mut conversion_validation);
        conversion_validation.extend(ordinary.into_iter().map(OrdinaryDiagnostic::visible));
        let mut diagnostics = Vec::new();
        let mut promises: BTreeMap<PathBuf, Vec<Diagnostic>> = BTreeMap::new();
        for finding in conversion_validation.complete().into_presented() {
            use carina_core::validation::{OrdinaryFinding, PresentedFinding};
            match finding {
                PresentedFinding::Ordinary(OrdinaryFinding::Resource(error)) => {
                    if let Some(location) = error.location() {
                        let finding =
                            carina_core::parser::Located::new(location.clone(), error.message());
                        diagnostics.extend(render_merged(
                            doc,
                            &finding,
                            DiagnosticSeverity::ERROR,
                            finding.detail().clone(),
                        ));
                    }
                }
                PresentedFinding::Ordinary(OrdinaryFinding::Client(diagnostic)) => {
                    match *diagnostic {
                        OrdinaryDiagnostic::Visible(diagnostic) => diagnostics.push(*diagnostic),
                    }
                }
                PresentedFinding::FunctionPromise(finding) => {
                    let overrides = self.analysis_sources.borrow();
                    let root_directory = doc.source_file().parent().map(PathIdentity::new);
                    let current_root_context = self
                        .open_sources
                        .iter()
                        .filter(|(path, _)| path.parent().map(PathIdentity::new) == root_directory)
                        .all(|(path, buffer)| {
                            overrides
                                .analyzed_source(path)
                                .is_some_and(|source| source.as_ref() == buffer.as_ref())
                        });

                    let path = finding.location().file().path();
                    let diagnostic = if path == doc.source_file() {
                        render_merged(
                            doc,
                            &finding,
                            DiagnosticSeverity::ERROR,
                            finding.detail().to_string(),
                        )
                    } else if current_root_context
                        && path.parent().map(PathIdentity::new) != root_directory
                    {
                        analyzed_range(finding.location(), self.open_sources, &overrides).map(
                            |range| Diagnostic {
                                range,
                                severity: Some(DiagnosticSeverity::ERROR),
                                source: Some("carina".into()),
                                message: finding.detail().to_string(),
                                ..Default::default()
                            },
                        )
                    } else {
                        None
                    };
                    let Some(diagnostic) = diagnostic else {
                        continue;
                    };
                    let destination = promises
                        .entry(self.publication_key(doc, finding.location().file()))
                        .or_default();
                    if !destination.contains(&diagnostic) {
                        destination.push(diagnostic);
                    }
                }
                PresentedFinding::Conversion(error) => {
                    let finding = carina_core::parser::Located::new(
                        error.location().clone(),
                        error.message().to_owned(),
                    );
                    if let Some(mut diagnostic) = render_merged(
                        doc,
                        &finding,
                        DiagnosticSeverity::ERROR,
                        finding.detail().clone(),
                    ) {
                        diagnostic.code = Some(tower_lsp::lsp_types::NumberOrString::String(
                            error.code().to_owned(),
                        ));
                        diagnostics.push(diagnostic);
                    }
                }
            }
        }

        let mut routed = self.routed_findings.borrow_mut();
        for (path, mut promises) in promises {
            let destination = if path == doc.source_file() {
                &mut diagnostics
            } else {
                routed.entry(path).or_default()
            };
            promises.retain(|finding| !destination.contains(finding));
            *destination = merge_function_promise_diagnostics(
                std::mem::take(destination),
                promises,
                |finding| {
                    Some((
                        (),
                        Some((finding.range.start.line, finding.range.start.character)),
                    ))
                },
            );
        }
        diagnostics
    }

    fn collect_diagnostics_in(
        &self,
        doc: &Document,
        current_file_path: Option<&Path>,
        conversion_validation: &mut carina_core::validation::ConversionValidation<
            OrdinaryDiagnostic,
        >,
    ) -> Vec<Diagnostic> {
        #[cfg(test)]
        if let Some(current_file_path) = current_file_path {
            assert_eq!(
                doc.source_file(),
                current_file_path,
                "document source path must match the analyzed path",
            );
        }
        let mut diagnostics = Vec::new();
        let provider_validation_deduplicator = ProviderValidationDeduplicator::default();
        let text = doc.text();
        let buffer_parsed = doc.parsed();
        // Duplicate declarations can prevent runtime parsing while leaving a
        // complete syntax inventory. Keep directive diagnostics in that case.
        let recovered_metadata = buffer_parsed
            .is_none()
            .then(|| carina_core::parser::parse_syntax_inventory(&text, doc.source_file()).ok())
            .flatten();
        let buffer_metadata = buffer_parsed
            .map(|parsed| &parsed.parser_binding_metadata)
            .or(recovered_metadata.as_ref());
        if let Some(metadata) = buffer_metadata {
            for finding in carina_core::validation::resource_directive_findings(metadata) {
                if let Some(diagnostic) = render_merged(
                    doc,
                    finding,
                    DiagnosticSeverity::ERROR,
                    finding.detail().to_string(),
                ) {
                    diagnostics.push(diagnostic);
                }
            }
        }
        let buffer_analysis =
            buffer_parsed.and_then(|parsed| analysis_tree(doc, parsed, &mut diagnostics));
        let pinned_base = current_file_path
            .and_then(|path| path.parent())
            .and_then(|path| carina_core::paths::ResolvedPath::new(path).ok());
        let base_path = pinned_base.as_ref();
        let current_file_name = current_file_path.map(|path| {
            path.file_name()
                .expect("a current file path must name a file")
        });
        let overrides = match self.source_snapshot.cloned().map_or_else(
            || directory_source_snapshot(doc, current_file_path, self.open_sources),
            Ok,
        ) {
            Ok(overrides) => overrides,
            Err(error) => {
                diagnostics.push(Diagnostic {
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some("carina".into()),
                    message: error.to_string(),
                    ..Default::default()
                });
                return diagnostics;
            }
        };
        *self.analysis_sources.borrow_mut() = overrides.clone();
        let current_file_name = current_file_name.map(|name| name.to_string_lossy());
        let current_file_name = current_file_name.as_deref();

        // Build the directory-scoped merged parse once up-front — it is
        // the authoritative source of truth for every check that needs
        // cross-file context: undefined-identifier (#2132), upstream-
        // state field references, for-iterable bindings, unused-let
        // filtering, and exports type validation (#2134). The buffer is
        // substituted for its on-disk copy so diagnostics update on
        // keystrokes.
        let merged_attempt = base_path.map(|base| self.parse_merged_with_buffer(base, &overrides));
        let duplicates = match merged_attempt
            .as_ref()
            .and_then(|attempt| attempt.as_ref().ok())
        {
            Some(result) => result.directory.duplicate_declarations.clone(),
            None => match buffer_analysis.as_ref() {
                Some(tree) => carina_core::config_loader::find_duplicate_declarations_in_analysis(
                    doc.source_file(),
                    tree,
                ),
                None => carina_core::config_loader::find_duplicate_declarations_in_source(
                    &text,
                    doc.source_file(),
                ),
            },
        };
        let mut failed_directory_type_resolution = None;
        let directory_error_emitted = if let (Some(Err(error)), Some(current_file_path)) =
            (merged_attempt.as_ref(), current_file_path)
            && error
                .source_file()
                .is_some_and(|source_file| source_file == current_file_path)
            && let Some(parse_error) = error.parse_error()
        {
            // The directory parse has the classified sibling bindings and is
            // therefore more authoritative than the buffer-only parse (which
            // may have treated a sibling name as an enum identifier). One
            // exception is an unresolved declaration type: the bootstrap AST
            // retains that declaration and the typed resolver below can attach
            // its context and exact token span. In that case the typed finding
            // covers this coarse parser backstop.
            let type_resolution = buffer_analysis.as_ref().map(|tree| {
                carina_core::validation::resolve_file_type_exprs_from_analysis(
                    tree,
                    self.provider_context,
                    Some(carina_core::validation::TypeResolutionParserError::new(
                        Some(current_file_path),
                        parse_error,
                    )),
                )
                .1
            });
            let covered_by_typed_resolution = type_resolution
                .as_ref()
                .is_some_and(|report| report.covered_parser_error());
            if !covered_by_typed_resolution
                && !duplicates
                    .iter()
                    .any(|duplicate| duplicate.covers_parse_error(parse_error))
            {
                let mut findings = parse_error.diagnostics(
                    Some(current_file_path),
                    carina_core::parser::ParseDiagnosticStyle::Editor,
                );
                let local_range = doc.parse_error().and_then(|error| {
                    error
                        .diagnostics(
                            Some(doc.source_file()),
                            carina_core::parser::ParseDiagnosticStyle::EditorBuffer,
                        )
                        .into_iter()
                        .find_map(|finding| match finding {
                            carina_core::parser::ParseDiagnostic::Finding(_)
                            | carina_core::parser::ParseDiagnostic::ProviderSecret(_) => None,
                            carina_core::parser::ParseDiagnostic::Parser(parser) => {
                                parser.location().range()
                            }
                        })
                });
                for finding in &mut findings {
                    match finding {
                        carina_core::parser::ParseDiagnostic::Finding(_)
                        | carina_core::parser::ParseDiagnostic::ProviderSecret(_) => {}
                        carina_core::parser::ParseDiagnostic::Parser(parser) => {
                            parser.set_source_range(local_range.clone())
                        }
                    }
                }
                diagnostics.extend(self.render_parse_diagnostics(doc, findings));
            }
            failed_directory_type_resolution = type_resolution;
            true
        } else {
            false
        };
        let mut merged_result = merged_attempt.and_then(Result::ok);

        // Keep the parsed input stable while module-analysis results are filled
        // in. Cloning this Arc preserves the exact sealed directory without
        // cloning or revalidating the AST.
        let directory = merged_result
            .as_ref()
            .map(|result| Arc::clone(&result.directory));
        // A buffer parsed by itself cannot resolve sibling user functions.
        // When the authoritative directory parse succeeds, use its per-file
        // semantic AST for source-oriented checks instead of dropping every
        // check merely because the provisional document parse failed.
        let merged_current_file = current_file_path.and_then(|path| {
            directory
                .as_ref()
                .and_then(|directory| directory.semantic_file(path))
        });
        let current_parsed = buffer_parsed.or(merged_current_file);
        // A source parsed in isolation cannot know sibling function
        // declarations. Prefer the successful directory parse over that
        // provisional failure (notably a sibling user function used as a
        // `for` iterable). When the directory parse also fails—or there is no
        // directory context—the document-owned parse error remains
        // authoritative.
        if merged_result.is_none()
            && !directory_error_emitted
            && let Some(error) = doc.parse_error()
            && !duplicates
                .iter()
                .any(|duplicate| duplicate.covers_parse_error(error))
        {
            diagnostics.extend(buffer::render_document_parse_errors(doc));
        }
        diagnostics.extend(self.duplicate_declaration_diagnostics(doc, &duplicates));
        let merged = directory
            .as_ref()
            .map(|directory| directory.parsed.parsed());
        let merged_analysis =
            merged.and_then(|parsed| analysis_tree(doc, parsed, &mut diagnostics));
        let current_analysis = if buffer_parsed.is_some() {
            buffer_analysis
        } else {
            current_parsed.and_then(|parsed| analysis_tree(doc, parsed, &mut diagnostics))
        };
        let merged = merged.filter(|_| merged_analysis.is_some());
        let current_parsed = current_parsed.filter(|_| current_analysis.is_some());
        let preferred_analysis = merged_analysis.as_ref().or(current_analysis.as_ref());
        // Module checks need declaration and upstream authority before their
        // single run. Both use the same sealed directory throughout analysis.
        let type_resolution = failed_directory_type_resolution.take().or_else(|| {
            preferred_analysis.map(|tree| {
                carina_core::validation::resolve_file_type_exprs_from_analysis(
                    tree,
                    self.provider_context,
                    None,
                )
                .1
            })
        });
        let upstream_discovery =
            carina_core::upstream_exports::DiagnosticUpstreamDiscovery::discover(
                base_path,
                merged_analysis.as_ref(),
                self.provider_context,
                Some(&self.schemas),
                &overrides,
            );
        if let Some(error) = upstream_discovery.analysis_error() {
            let _ = analysis_result::<()>(doc, Err(error.clone()), &mut diagnostics);
        }
        let upstream_resolution = upstream_discovery.resolved();

        if let (Some(base), Some(result), Some(tree)) =
            (base_path, merged_result.as_mut(), merged_analysis.as_ref())
        {
            self.resolve_merged_modules(
                result,
                tree,
                base,
                upstream_discovery.type_source(),
                &overrides,
                conversion_validation,
            );
        }
        let expanded_graph =
            merged_result
                .as_ref()
                .and_then(|result| match &result.module_resolution {
                    checks::MergedModuleResolution::Expanded { graph } => Some(graph.as_ref()),
                    _ => None,
                });
        let expanded_analysis =
            expanded_graph.and_then(|graph| analysis_tree(doc, graph, &mut diagnostics));
        let expanded_graph = expanded_graph.filter(|_| expanded_analysis.is_some());
        if let (Some(base), Some(result), Some(tree)) =
            (base_path, merged_result.as_ref(), merged_analysis.as_ref())
        {
            diagnostics.extend(self.check_mixed_tag_key_styles(doc, base, &result.directory, tree));
        }
        if let Some(boundary_file) = current_parsed {
            let boundary =
                if carina_core::validation::is_module_definition(merged.unwrap_or(boundary_file)) {
                    carina_core::parser::ParserPlaceholderBoundary::ModuleDefinition
                } else {
                    carina_core::parser::ParserPlaceholderBoundary::ExpandedFile
                };
            if let Some(merged) = merged {
                diagnostics.extend(self.check_expansion_boundary(
                    doc,
                    merged,
                    boundary,
                    checks::ExpansionBoundaryScope::Authored,
                ));
                diagnostics.extend(self.check_expansion_boundary(
                    doc,
                    boundary_file,
                    boundary,
                    checks::ExpansionBoundaryScope::Unlocated,
                ));
            } else {
                diagnostics.extend(self.check_expansion_boundary(
                    doc,
                    boundary_file,
                    boundary,
                    checks::ExpansionBoundaryScope::All,
                ));
            }
        }
        if let (Some(current_file), Some(tree)) = (current_parsed, preferred_analysis) {
            diagnostics.extend(self.attribute_derived_anonymous_resource_diagnostics(
                doc,
                merged.unwrap_or(current_file),
                tree,
            ));
        }
        if let (Some(result), Some(current_file_path)) = (merged_result.as_ref(), current_file_path)
            && let Some(current_file) = result
                .directory
                .root_expanded_semantic_file(current_file_path)
        {
            let directory = result.directory.root_expanded();
            let current_tree = analysis_tree(doc, &current_file, &mut diagnostics);
            let directory_tree = analysis_tree(doc, &directory, &mut diagnostics);
            if let (Some(current_tree), Some(directory_tree)) =
                (current_tree.as_ref(), directory_tree.as_ref())
            {
                diagnostics.extend(self.loop_anonymous_identity_diagnostics(
                    doc,
                    (&current_file, current_tree),
                    (&directory, directory_tree),
                    expanded_graph.zip(expanded_analysis.as_ref()),
                    base_path.map(|base| base.source_label()).as_deref(),
                ));
            }
        }
        if let Some(result) = merged_result.as_ref() {
            for error in &result.analysis_errors {
                diagnostics.extend(render_analysis_invariant(doc, error));
            }
        }

        if let (Some(merged), Some((exports, resolve_errors))) =
            (merged_analysis.as_ref(), upstream_resolution.as_ref())
        {
            diagnostics.extend(self.check_upstream_state_field_references(
                doc,
                merged,
                exports,
                resolve_errors,
            ));
        }

        // carina#2191 Phase 5: surface `check_provider_instance_routing`
        // errors as editor diagnostics. CLI commands run the same pass in
        // their shared validation pipeline; LSP runs it against the merged
        // parse so users see the same "unknown provider instance" / "no
        // default instance for kind" message before `carina validate`.
        if let Some(tree) = merged_analysis.as_ref() {
            for finding in carina_core::parser::check_provider_instance_routing(tree) {
                if let Some(diagnostic) = render_merged(
                    doc,
                    &finding,
                    DiagnosticSeverity::ERROR,
                    finding.detail().to_string(),
                ) {
                    diagnostics.push(diagnostic);
                }
            }
        }

        // The diagnostic directory parse deliberately preserves a user-function
        // call when evaluating its body fails, so the rest of the editor checks
        // can still inspect the authored call. Run the strict resolver on a
        // clone after declaration resolution so the session already owns any
        // failed signatures. This surfaces source-owned body errors (for example, a
        // sibling call that binds a structural handle and then uses the
        // parameter bare). Resolution retains the parser-owned expression
        // location through the merged pass.
        if let Some(tree) = merged_analysis.as_ref()
            && let Err(error) = carina_core::parser::resolve_resource_refs_from_analysis(
                tree,
                self.provider_context,
            )
        {
            diagnostics.extend(render_analysis_resolution_error(doc, &error));
        }
        // Every catalog runs the same declaration producers. An incomplete
        // catalog records deferrals; a loaded owner produces strict diagnostics.
        {
            let custom_type_findings = match merged {
                Some(_) => type_resolution
                    .as_ref()
                    .map(|report| report.diagnostics().to_vec())
                    .unwrap_or_default(),
                None => {
                    if let Some(tree) = current_analysis.as_ref()
                        && let Err(error) = carina_core::parser::resolve_resource_refs_from_analysis(
                            tree,
                            self.provider_context,
                        )
                    {
                        diagnostics.extend(render_analysis_resolution_error(doc, &error));
                    }
                    type_resolution
                        .as_ref()
                        .map(|report| report.diagnostics().to_vec())
                        .unwrap_or_default()
                }
            };
            for finding in custom_type_findings {
                if let Some(diagnostic) = render_merged(
                    doc,
                    &finding,
                    DiagnosticSeverity::ERROR,
                    finding.detail().to_string(),
                ) {
                    diagnostics.push(diagnostic);
                }
            }
        }

        // Prefer the directory-merged parse so cross-file binding refs
        // resolve; fall back to the buffer-only parse otherwise.
        if let Some(tree) = preferred_analysis
            && let Some(argument_types) = type_resolution
                .as_ref()
                .map(|report| report.resolved_argument_types())
        {
            diagnostics.extend(self.check_depends_on(doc, tree, argument_types));
        }
        if let Some(tree) = preferred_analysis {
            diagnostics.extend(self.check_wait_bindings(doc, tree));
            diagnostics.extend(self.check_deferred_populate_refs(doc, tree));
        }

        // Provider-attribute finalize diagnostic (#2717 / #2753): if a
        // non-literal `default_tags` (or future deferred attribute) does
        // not resolve to the expected shape, surface that error as a
        // diagnostic so editors flag it the same way `carina validate`
        // does.
        if let Some(base) = base_path
            && let Some(err) = self.finalize_provider_diagnostic(base, &overrides)
        {
            for diagnostic in render_analysis_resolution_error(doc, &err) {
                if !diagnostics.contains(&diagnostic) {
                    diagnostics.push(diagnostic);
                }
            }
        }

        // Directory binding authority for parser-owned reference occurrences.
        // When the merged parse succeeds, `BindingNameSet::from_parsed`
        // yields every binding declared anywhere in the directory. When
        // it fails (`merged = None` because a parse error somewhere in
        // the directory blocked the merge), fall back to a per-file
        // resilient walk: parse each sibling `.crn` independently,
        // swallow per-file errors, run `BindingNameSet::from_parsed` on
        // each successful parse. Without this, sibling-defined
        // bindings (including `arguments`, `import`, `fn`, ...) redline
        // as Unknown the moment any sibling fails to parse (#2445).
        // When no `base_path` is available at all, the buffer-only scan
        // remains the last resort.
        let declared_providers = self.extract_declared_provider_names(&text);
        let known_bindings: HashSet<String> = match (merged, base_path) {
            (Some(merged), _) => carina_core::binding_index::BindingNameSet::from_parsed(merged)
                .iter_names()
                .map(String::from)
                .collect(),
            (None, Some(base)) => {
                self.collect_sibling_binding_names(&text, current_file_name, base)
            }
            (None, None) => current_parsed.map_or_else(
                || self.extract_resource_bindings(crate::completion::DslSource::BufferOnly(&text)),
                |parsed| {
                    carina_core::binding_index::BindingNameSet::from_parsed(parsed)
                        .iter_names()
                        .map(String::from)
                        .collect()
                },
            ),
        };
        let undefined_references = preferred_analysis
            .map(|tree| {
                self.undefined_reference_findings(tree, &known_bindings, &declared_providers)
            })
            .unwrap_or_default();
        for finding in &undefined_references {
            diagnostics.extend(render_merged(
                doc,
                finding,
                DiagnosticSeverity::ERROR,
                finding.detail().to_string(),
            ));
        }

        // Semantic analysis on parsed file
        if let (Some(parsed), Some(tree), Some(preferred_tree)) = (
            current_parsed,
            current_analysis.as_ref(),
            preferred_analysis,
        ) {
            diagnostics.extend(self.check_configuration_placement(doc, preferred_tree));
            diagnostics.extend(self.check_backend_config(
                doc,
                merged_result.as_ref(),
                merged_analysis.as_ref(),
            ));

            // Check provider region
            diagnostics.extend(self.check_provider_region(
                doc,
                preferred_tree,
                &provider_validation_deduplicator,
            ));
            let default_tag_diagnostics = if let Some(graph) = expanded_graph {
                self.check_provider_default_tags(
                    doc,
                    preferred_tree,
                    &graph.providers,
                    &carina_core::binding_index::ResolvedBindings::for_expanded_validation(graph),
                )
            } else {
                self.check_provider_default_tags(
                    doc,
                    preferred_tree,
                    preferred_tree.providers(),
                    &carina_core::binding_index::ResolvedBindings::for_authored_validation(
                        merged.unwrap_or(parsed),
                    ),
                )
            };
            diagnostics.extend(default_tag_diagnostics);

            // Check for unloaded providers
            diagnostics.extend(self.check_unloaded_providers(doc, preferred_tree));

            if let Some(base) = base_path {
                diagnostics.extend(self.check_upstream_state_sources(doc, preferred_tree, base));
            }
            // Build the canonical validation-target index from the merged,
            // module-expanded parse when available. The checks still walk the
            // buffer-only AST for source anchoring, but their binding authority
            // must include sibling resources and expanded compositions. Fall
            // back to the buffer parse only when directory merging failed. This
            // deliberately gives both composition-attribute existence checks
            // and `check_resource_ref_type_mismatch` directory-wide targets.
            let directive_boundary =
                if carina_core::validation::is_module_definition(merged.unwrap_or(parsed)) {
                    carina_core::parser::ParserPlaceholderBoundary::ModuleDefinition
                } else {
                    carina_core::parser::ParserPlaceholderBoundary::ExpandedFile
                };
            let directive_errors = if let Some(graph) = expanded_graph {
                graph.directive_resolution_errors(
                    directive_boundary,
                    &self.schemas,
                    self.provider_context.catalog(),
                )
            } else {
                merged.unwrap_or(parsed).directive_resolution_errors(
                    directive_boundary,
                    &self.schemas,
                    self.provider_context.catalog(),
                )
            };
            let directive_errors = match directive_errors {
                Ok(errors) => errors,
                Err(error) => {
                    diagnostics.push(Diagnostic {
                        range: Range::default(),
                        severity: Some(DiagnosticSeverity::ERROR),
                        source: Some("carina".into()),
                        message: error.to_string(),
                        ..Default::default()
                    });
                    Vec::new()
                }
            };
            let mut directive_sites = HashSet::new();
            for error in directive_errors {
                if !directive_sites.insert((error.resource().to_owned(), error.diagnostic_key())) {
                    continue;
                }
                for finding in error
                    .diagnostics()
                    .expect("expansion boundary provenance invariant")
                {
                    diagnostics.extend(render_merged(
                        doc,
                        &finding,
                        DiagnosticSeverity::ERROR,
                        error.message(),
                    ));
                }
            }
            let pre_expansion_input = merged.unwrap_or(parsed);
            let mut admission_file = pre_expansion_input.clone();
            if merged.is_none()
                && let Ok(tree) = carina_core::parser::AnalysisTree::try_from_file(&admission_file)
            {
                match carina_core::parser::resolve_resource_refs_from_analysis(
                    &tree,
                    self.provider_context,
                ) {
                    Ok(resolved) => admission_file = resolved,
                    Err(error) => {
                        if matches!(&error, carina_core::parser::AnalysisResolutionError::Diagnostic(finding)
                                if matches!(finding.detail(), ParseError::Leaf(ParseErrorLeaf::SecretDerivedBackendAttribute { .. })))
                        {
                            diagnostics.extend(render_analysis_resolution_error(doc, &error));
                        }
                    }
                }
            }
            let canonical_pre_expansion = canonicalize_file_prefixes(admission_file, &self.schemas);
            let pre_expansion_configuration = canonical_pre_expansion.judge(
                self.provider_context.catalog(),
                upstream_discovery.type_source(),
            );
            if let Some(tree) = analysis_result(
                doc,
                pre_expansion_configuration.parsed().analysis_tree(),
                &mut diagnostics,
            ) {
                diagnostics.extend(self.check_for_iterable_bindings(doc, &tree));
            }
            let expression_report = pre_expansion_configuration.judged().report();
            let declaration_findings = match expression_report.slot_admission() {
                Ok(report) => report.findings(),
                Err(_) => expression_report.inference_findings(),
            };
            if let Ok(report) = expression_report.slot_admission() {
                conversion_validation
                    .admit_configuration(report, carina_core::validation::FindingSubject::Root);
            }

            let source_findings: Vec<_> = match expression_report.slot_admission() {
                Ok(report) => report.diagnostic_findings().cloned().collect(),
                Err(_) => expression_report
                    .inference_diagnostic_findings()
                    .cloned()
                    .collect(),
            };
            for finding in &source_findings {
                if let Some(diagnostic) = render_merged(
                    doc,
                    finding,
                    DiagnosticSeverity::ERROR,
                    finding.detail().to_string(),
                ) && !diagnostics.contains(&diagnostic)
                {
                    let owner = expression_report
                        .expression(finding.location())
                        .ok()
                        .and_then(|expression| expression.boundary_owner());
                    let owned_range = owner.and_then(|owner| {
                        render_merged(
                            doc,
                            &carina_core::parser::Located::new(owner.clone(), ()),
                            DiagnosticSeverity::ERROR,
                            String::new(),
                        )
                        .map(|diagnostic| diagnostic.range)
                    });
                    if owned_range.is_some_and(|range| {
                        diagnostics.iter().any(|existing| {
                            existing.range == range
                                && existing.severity == Some(DiagnosticSeverity::ERROR)
                        })
                    }) {
                        continue;
                    }
                    diagnostics.push(diagnostic);
                }
            }
            let semantic_view = checks::SemanticView::for_analysis(merged, base_path.is_some());
            let empty_upstream_exports = Default::default();
            let upstream_exports = upstream_resolution
                .as_ref()
                .map(|(exports, _)| exports)
                .unwrap_or(&empty_upstream_exports);
            let module_signatures = base_path
                .map(|base| {
                    expanded_graph.map_or_else(
                        || {
                            carina_core::module_resolver::load_resolved_module_signatures_with_overrides(
                                pre_expansion_input,
                                base,
                                self.provider_context.catalog(),
                                &overrides,
                            )
                        },
                        |graph| {
                            carina_core::module_resolver::load_resolved_module_signatures_with_overrides(
                                graph,
                                base,
                                self.provider_context.catalog(),
                                &overrides,
                            )
                        },
                    )
                })
                .unwrap_or_default();
            let validation_inputs = self.validation_inputs(
                pre_expansion_configuration.judged(),
                upstream_exports,
                &module_signatures,
            );
            let expanded_upstream_discovery =
                carina_core::upstream_exports::DiagnosticUpstreamDiscovery::discover(
                    base_path,
                    expanded_analysis.as_ref(),
                    self.provider_context,
                    Some(&self.schemas),
                    &overrides,
                );
            if let Some(error) = expanded_upstream_discovery.analysis_error() {
                let _ = analysis_result::<()>(doc, Err(error.clone()), &mut diagnostics);
            }
            let expanded_upstream_exports = expanded_upstream_discovery
                .resolved()
                .map(|(exports, _)| exports);
            let expanded_canonical = expanded_graph
                .map(|graph| canonicalize_file_prefixes(graph.clone(), &self.schemas));
            let expanded_configuration = expanded_canonical.as_ref().map(|graph| {
                graph.judge(
                    self.provider_context.catalog(),
                    expanded_upstream_discovery.type_source(),
                )
            });
            // Cross-directory findings also depend on the root's inputs.
            // Another open root file may have changed a call or its argument.
            // Publish those contexts only from an analysis whose root texts
            // match the directory snapshot. Local diagnostics still belong to
            // the analyzed document; the snapshot contains every open sibling.
            let root_directory = doc.source_file().parent().map(PathIdentity::new);
            let current_root_context = self
                .open_sources
                .iter()
                .filter(|(path, _)| path.parent().map(PathIdentity::new) == root_directory)
                .all(|(path, buffer)| {
                    overrides
                        .analyzed_source(path)
                        .is_some_and(|source| source.as_ref() == buffer.as_ref())
                });
            let secret_use_report = expanded_configuration.as_ref().map_or_else(
                || pre_expansion_configuration.judged().secret_uses(),
                |configuration| configuration.judged().secret_uses(),
            );
            for finding in secret_use_report.findings() {
                if !current_root_context
                    && finding
                        .location()
                        .file()
                        .path()
                        .parent()
                        .map(PathIdentity::new)
                        != root_directory
                {
                    continue;
                }
                if let Some((path, diagnostic)) =
                    render_secret_use(doc, finding, self.open_sources, &overrides)
                {
                    if path == doc.source_file() {
                        if !diagnostics
                            .iter()
                            .any(|existing| same_diagnostic(existing, &diagnostic))
                        {
                            diagnostics.push(diagnostic);
                        }
                    } else {
                        let mut routed = self.routed_findings.borrow_mut();
                        let findings = routed.entry(path).or_default();
                        if !findings
                            .iter()
                            .any(|existing| same_diagnostic(existing, &diagnostic))
                        {
                            findings.push(diagnostic);
                        }
                    }
                }
            }

            let expanded_validation_tree =
                expanded_configuration.as_ref().and_then(|configuration| {
                    analysis_result(doc, configuration.analysis_tree(), &mut diagnostics)
                });
            let expanded_validation_inputs =
                expanded_configuration.as_ref().and_then(|configuration| {
                    let tree = expanded_validation_tree.as_ref()?;
                    Some(ExpandedDiagnosticValidationInputs {
                        configuration,
                        resources: tree.resources().collect(),
                        binding_index: configuration.parsed().binding_index_in_session(
                            expanded_upstream_exports,
                            &module_signatures,
                            self.provider_context,
                        ),
                    })
                });
            let DiagnosticValidationInputs {
                binding_use_context,
                binding_index,
                binding_use_report,
                export_value_bindings,
            } = validation_inputs;
            let promise_findings = expanded_validation_inputs.as_ref().map_or_else(
                || {
                    pre_expansion_configuration
                        .judged()
                        .function_type_promise_findings(&binding_index)
                },
                |inputs| {
                    inputs
                        .configuration
                        .judged()
                        .function_type_promise_findings(&inputs.binding_index)
                },
            );
            conversion_validation.include_function_promises(promise_findings);
            // Validate non-resource declarations authored in the open file,
            // even when no typed resource sink consumes them. Binding and
            // schema authority remains directory-wide, while source anchoring
            // comes from each authored operator.
            for finding in pre_expansion_configuration.integer_arithmetic_findings(&binding_index) {
                if let Some(diagnostic) = render_merged(
                    doc,
                    &finding,
                    DiagnosticSeverity::ERROR,
                    finding.detail().to_string(),
                ) && !diagnostics.contains(&diagnostic)
                {
                    diagnostics.push(diagnostic);
                }
            }
            // The shared authority owns ordinary direct bare-binding sinks
            // even when they succeed. Admitted single builtin string
            // constructions retain their enclosing schema value checks.
            // Native interpolation leaves its enclosing schema check active.
            // An enum-typed argument must not
            // be reinterpreted by the LSP's legacy BindingIndex pass using a
            // differently enriched bootstrap identity. Nested uses keep the
            // surrounding schema walk to validate unrelated sibling leaves.
            let binding_error_sinks = pre_expansion_configuration
                .parsed()
                .bare_binding_uses()
                .uses()
                // Main's suppression applies to uses authored in this buffer.
                // Directory-only recognition still supplies binding findings,
                // but must not consume the buffer's separate schema finding.
                // Suppression keys themselves always come from this canonical view.
                .filter(|use_site| {
                    parsed.bare_binding_uses().uses().any(|authored| {
                        carina_core::validation::same_authored_use(authored, use_site)
                    })
                })
                .filter(|use_site| {
                    pre_expansion_configuration
                        .parsed()
                        .binding_use_authority_owns_use(
                            &binding_use_context,
                            &binding_use_report,
                            use_site,
                        )
                })
                .filter_map(|use_site| match &use_site.owner {
                    carina_core::parser::BindingUseOwner::Resource(address) => Some((
                        address.resource_id().clone(),
                        use_site.path.root_name().to_string(),
                    )),
                    carina_core::parser::BindingUseOwner::ModuleArgument { .. } => None,
                })
                .collect::<HashSet<_>>();
            let pending_resource_sinks = pre_expansion_configuration
                .parsed()
                .bare_binding_uses()
                .pending_slots()
                .filter_map(|slot| match &slot.owner {
                    carina_core::parser::BindingUseOwner::Resource(address) => Some((
                        address.resource_id().clone(),
                        slot.path.root_name().to_string(),
                    )),
                    carina_core::parser::BindingUseOwner::ModuleArgument { .. } => None,
                })
                .collect::<HashSet<_>>();
            for finding in binding_use_report.resource_findings() {
                let located = finding.diagnostic();
                let Some(mut diagnostic) = render_merged(
                    doc,
                    &located,
                    DiagnosticSeverity::ERROR,
                    finding.error.to_string(),
                ) else {
                    continue;
                };
                if let Some(type_error) = finding.error.type_error() {
                    decorate_schema_diagnostic(&mut diagnostic, type_error);
                }
                diagnostics.push(diagnostic);
            }
            let authored_inputs = if let Some(graph) = expanded_graph {
                graph.authored_inputs().cloned()
            } else {
                match directory.as_ref() {
                    Some(directory) => Ok(
                        carina_core::input_rules::AuthoredInputs::for_directory_in_session(
                            &directory.parsed,
                            self.provider_context,
                        ),
                    ),
                    None => doc
                        .parsed()
                        .ok_or(carina_core::input_rules::AuthoredInputUnavailable)
                        .and_then(|parsed| parsed.authored_inputs())
                        .map(|inputs| inputs.resolved_in_session(self.provider_context)),
                }
            };
            let input_findings = authored_inputs
                .map_err(carina_core::provider::HostError::from)
                .map(|inputs| {
                    carina_core::input_rules::check_authored_inputs(&inputs, &self.schemas)
                });
            let input_owners = preferred_tree
                .resources()
                .map(|resource| (resource.id(), resource))
                .collect::<std::collections::HashMap<_, _>>();
            match input_findings {
                Ok(report) => {
                    for outcome in report {
                        use carina_core::input_rules::{
                            AuthoredInputOutcome, InputFindingSeverity,
                        };
                        let (resource_id, location, severity, message) = match &outcome {
                            AuthoredInputOutcome::Finding(finding) => (
                                finding.resource_id(),
                                finding.authored_location(),
                                match finding.severity() {
                                    InputFindingSeverity::Error => DiagnosticSeverity::ERROR,
                                    InputFindingSeverity::Warning => DiagnosticSeverity::WARNING,
                                },
                                finding.to_string(),
                            ),
                            AuthoredInputOutcome::Pending(_) => continue,
                            AuthoredInputOutcome::PreparationFailed(error) => (
                                error.resource_id(),
                                error.authored_location(),
                                DiagnosticSeverity::ERROR,
                                error.to_string(),
                            ),
                        };
                        let code = match &outcome {
                            AuthoredInputOutcome::Finding(finding) => {
                                Some(tower_lsp::lsp_types::NumberOrString::String(
                                    finding.violation().code().to_string(),
                                ))
                            }
                            _ => None,
                        };
                        let location = location.or_else(|| {
                            input_owners
                                .get(resource_id)
                                .map(|resource| resource.type_location())
                        });
                        if let Some(location) = location {
                            diagnostics.extend(
                                render_merged(
                                    doc,
                                    &carina_core::parser::Located::new(location.clone(), ()),
                                    severity,
                                    message,
                                )
                                .map(|mut diagnostic| {
                                    diagnostic.code = code.clone();
                                    diagnostic
                                }),
                            );
                        } else {
                            diagnostics.push(Diagnostic {
                                range: Range::default(),
                                severity: Some(severity),
                                source: Some("carina".into()),
                                code,
                                message,
                                ..Default::default()
                            });
                        }
                    }
                }
                Err(error) => diagnostics.push(Diagnostic {
                    range: Range::default(),
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some("carina".into()),
                    message: error.to_string(),
                    ..Default::default()
                }),
            }
            diagnostics.extend(self.check_user_function_ref_types(
                doc,
                preferred_tree,
                &binding_index,
                expression_report,
            ));
            let expanded_compositions = expanded_graph.map(|graph| graph.compositions.as_slice());
            let resolver_constraint_findings = match merged_result.as_ref() {
                Some(result) => match &result.module_resolution {
                    checks::MergedModuleResolution::Expanded { .. } => Vec::new(),
                    checks::MergedModuleResolution::ConstraintFailed {
                        findings,
                        errors: _errors,
                    } => findings.clone(),
                    checks::MergedModuleResolution::Unowned { errors: _errors } => Vec::new(),
                    checks::MergedModuleResolution::Unanalyzed => Vec::new(),
                },
                None => Vec::new(),
            };
            let residual_errors: &[carina_core::module_resolver::ResidualModuleResolutionError] =
                match merged_result.as_ref() {
                    Some(result) => match &result.module_resolution {
                        checks::MergedModuleResolution::Expanded { .. } => &[],
                        checks::MergedModuleResolution::ConstraintFailed {
                            findings: _findings,
                            errors,
                        } => errors.as_slice(),
                        checks::MergedModuleResolution::Unowned { errors } => errors.as_slice(),
                        checks::MergedModuleResolution::Unanalyzed => &[],
                    },
                    None => &[],
                };
            let authored_findings = if let Some(result) = merged_result.as_ref() {
                result.authored_module_findings.clone()
            } else {
                let result = carina_core::validation::check_module_calls_with_overrides(
                    carina_core::validation::ModuleCallCheckInput {
                        authored: parsed,
                        semantic: merged,
                        base_dir: base_path,
                        imported_signatures: &module_signatures,
                        provider_context: self.provider_context,
                        schemas: &self.schemas,
                        binding_use_report: &binding_use_report,
                        bindings: &binding_index,
                        reference_checks:
                            carina_core::validation::ModuleCallReferenceChecks::Enabled,
                    },
                    &overrides,
                )
                .map(|findings| {
                    findings.into_full_validation(
                        conversion_validation,
                        carina_core::validation::FindingSubject::Root,
                        self,
                    )
                });
                analysis_result(doc, result, &mut diagnostics).unwrap_or_default()
            };
            let expanded_binding_findings = match expanded_compositions {
                Some(compositions) => carina_core::validation::check_expanded_module_calls(
                    carina_core::validation::ExpandedModuleCallCheckInput::BindingUses {
                        binding_use_report: &binding_use_report,
                        compositions,
                    },
                    self.provider_context.catalog(),
                ),
                None => Vec::new(),
            };
            let expanded_reference_findings = match expanded_validation_inputs.as_ref() {
                Some(inputs) => carina_core::validation::check_expanded_module_calls(
                    carina_core::validation::ExpandedModuleCallCheckInput::References {
                        compositions: inputs.configuration.parsed().compositions,
                        bindings: &inputs.binding_index,
                    },
                    self.provider_context.catalog(),
                ),
                None => Vec::new(),
            };
            let findings = carina_core::validation::merge_module_call_findings([
                authored_findings,
                expanded_binding_findings,
                expanded_reference_findings,
                resolver_constraint_findings,
            ]);
            diagnostics.extend(render_module_call_findings(doc, &findings));
            if let Some(base_path) = base_path {
                for error in residual_errors {
                    if error.element_diagnostic().is_some_and(|element| {
                        declaration_findings
                            .iter()
                            .any(|finding| finding.location() == element.location())
                    }) {
                        continue;
                    }
                    diagnostics.extend(
                        self.module_resolver_error_diagnostics(doc, tree, error, base_path),
                    );
                }
            }
            conversion_validation.include(expression_report);
            let prior_diagnostics = std::mem::take(&mut diagnostics);
            conversion_validation.extend(
                prior_diagnostics
                    .iter()
                    .cloned()
                    .map(OrdinaryDiagnostic::visible),
            );
            if let Some(configuration) = &expanded_configuration {
                conversion_validation.include(configuration.judged().report());
            }
            let authored_tree = analysis_result(
                doc,
                pre_expansion_configuration.analysis_tree(),
                &mut diagnostics,
            );
            // Keep main's per-file semantic projection: a sibling's concrete
            // value must not replace an authored reference before admission.
            // This tree supplies values only; the canonical owner supplies all
            // keys, generated values, schema and admission authority.
            let semantic_tree = current_file_path
                .and_then(|path| directory.as_ref()?.semantic_file(path))
                .and_then(semantic_tree_for_values);
            // Main evaluates a separate buffer copy for function-call display;
            // folding directory references into admission would change wording.
            let evaluated_buffer = match carina_core::parser::resolve_resource_refs_from_analysis(
                tree,
                self.provider_context,
            ) {
                Ok(file) => Some(file),
                Err(error) => {
                    if matches!(&error, carina_core::parser::AnalysisResolutionError::Diagnostic(finding)
                        if matches!(finding.detail(), ParseError::Leaf(ParseErrorLeaf::SecretDerivedBackendAttribute { .. })))
                    {
                        diagnostics.extend(render_analysis_resolution_error(doc, &error));
                    }
                    None
                }
            };
            let evaluated_buffer_tree =
                evaluated_buffer.as_ref().and_then(semantic_tree_for_values);
            // Syntax correspondence is checked against the document's own
            // parser locations, even when its source label cannot bind an owner
            // in the canonical directory view.
            for resource in tree.project_resources() {
                if resource.schema(&self.schemas).is_none() {
                    continue;
                }
                for name in resource.attributes().keys() {
                    let location = resource
                        .attribute_value_location(name, &carina_core::schema::FieldPath::new());
                    if let Err(error) = expression_report.expression(location) {
                        let finding = carina_core::parser::Located::new(location.clone(), error);
                        if let Some(diagnostic) = render_merged(
                            doc,
                            &finding,
                            DiagnosticSeverity::ERROR,
                            finding.detail().to_string(),
                        ) && !prior_diagnostics.contains(&diagnostic)
                            && !diagnostics.contains(&diagnostic)
                        {
                            diagnostics.push(diagnostic);
                        }
                    }
                }
            }
            if let (Some(inputs), Some(canonical_tree)) = (
                expanded_validation_inputs.as_ref(),
                expanded_validation_tree.as_ref(),
            ) {
                // A rejected call already owns the diagnostic. Do not add a
                // downstream resource consequence of that same rejection.
                let rejected_calls: Vec<_> = prior_diagnostics
                    .iter()
                    .chain(diagnostics.iter())
                    .filter(|diagnostic| diagnostic.severity == Some(DiagnosticSeverity::ERROR))
                    .map(|diagnostic| diagnostic.range)
                    .collect();
                let authored_ids: HashSet<_> = tree
                    .project_resources()
                    .map(|resource| resource.id().clone())
                    .collect();
                // Unknown schemas cannot produce admission owners. Preserve replay's
                // observation of module resources declined before binding.
                #[cfg(feature = "test-utils")]
                for resource in inputs.configuration.parsed().resources {
                    if !authored_ids.contains(&resource.id)
                        && matches!(
                            &resource.module_source,
                            Some(carina_core::resource::ModuleSource::Module(_))
                        )
                        && self.schemas.get_for(resource).is_none()
                    {
                        replay_coverage::missing_schema(
                            AdmissionPath::Expanded,
                            &resource.id.provider,
                        );
                        replay_coverage::declined(ExpandedDeclineReason::MissingSchema);
                        replay_coverage::declined_outcome(false);
                    }
                }
                for resource in canonical_tree.managed_resources() {
                    if authored_ids.contains(resource.id()) {
                        continue;
                    }
                    let Some(carina_core::resource::ModuleSource::Module(origin)) =
                        &resource.module_source()
                    else {
                        continue;
                    };
                    let call = &origin.module_call_path().root().id;
                    let Some(report) = admission_or_diagnostic(
                        doc,
                        call.declaration_location(),
                        inputs.admit_owner(
                            conversion_validation,
                            resource,
                            carina_core::validation::admission::attributes::SlotPrechecks::Reported(
                                &binding_use_report,
                            ),
                            self.provider_context,
                        ),
                        &mut diagnostics,
                    ) else {
                        #[cfg(feature = "test-utils")]
                        replay_coverage::declined_outcome(false);
                        continue;
                    };
                    let (values, _prefixes_reported_by_file) = report.values.as_parts();
                    for error in values.errors() {
                        if preferred_tree.loop_child_owns_module_lookup(call, error) {
                            continue;
                        }
                        let finding = carina_core::parser::Located::new(
                            call.declaration_location().clone(),
                            error,
                        );
                        if let Some(diagnostic) = render_merged(
                            doc,
                            &finding,
                            DiagnosticSeverity::ERROR,
                            format!("{}: {}", resource.id(), finding.detail()),
                        ) && !rejected_calls.contains(&diagnostic.range)
                            && !prior_diagnostics.contains(&diagnostic)
                            && !diagnostics.contains(&diagnostic)
                        {
                            diagnostics.push(diagnostic);
                        }
                    }
                }
            }
            // The canonical files supply both owners and values. Raw document trees remain only for syntax checks.
            publish_prefix_rejections(doc, &pre_expansion_configuration, &mut diagnostics);
            if let Some(configuration) = &expanded_configuration {
                publish_prefix_rejections(doc, configuration, &mut diagnostics);
            }
            // Every document publishes from its own directory analysis. This
            // includes that directory's imported children when expansion succeeds;
            // a module buffer never selects an outer caller graph for prefixes.
            let prefix_publication = expanded_configuration
                .as_ref()
                .map(|configuration| configuration.deferred_prefix_publication())
                .unwrap_or_else(|| pre_expansion_configuration.deferred_prefix_publication());
            self.publish_deferred_prefixes(doc, prefix_publication, &overrides, &mut diagnostics);
            let resource_diagnostics_start = diagnostics.len();
            if let Some(authored_tree) = &authored_tree {
                for resource in authored_tree
                    .project_resource_refs()
                    .filter(|resource| resource.location().file().path() == doc.source_file())
                {
                    if resource.schema(&self.schemas).is_none() {
                        self.report_missing_resource_schema(
                            doc,
                            authored_tree.syntax(),
                            resource,
                            &mut diagnostics,
                        );
                    }
                }
                for rref in authored_tree
                    .project_resources()
                    .filter(|resource| resource.location().file().path() == doc.source_file())
                {
                    let key = rref.authored_instance_key();
                    let Some(authored_source) = projection_or_diagnostic(
                        doc,
                        rref.id(),
                        rref.type_location(),
                        rref.project_values(tree),
                        &mut diagnostics,
                    ) else {
                        continue;
                    };
                    let authored_calls = authored_source
                        .values()
                        .iter()
                        .filter(|(_, value)| carina_core::parser::contains_function_call(value))
                        .map(|(name, _)| name.clone())
                        .collect::<HashSet<_>>();
                    let uses_composition_output = rref.references().iter().any(|reference| {
                        pre_expansion_input.module_calls.iter().any(|call| {
                            call.binding_name.as_ref().is_some_and(|binding| {
                                reference.binding_matches(|key| key.matches(binding))
                            })
                        })
                    });
                    // Preserve the composition-only route; compare existing source-instance identities across phases.
                    let selected = expanded_validation_inputs
                        .as_ref()
                        .filter(|_| uses_composition_output)
                        .and_then(|inputs| {
                            inputs.resources.iter().copied().find(|candidate| {
                                key.as_ref()
                                    .zip(candidate.authored_instance_key())
                                    .is_some_and(|(a, b)| a.same_source_instance(&b))
                            })
                        });
                    let rejected = expanded_validation_tree
                        .as_ref()
                        .filter(|_| uses_composition_output)
                        .is_some_and(|tree| {
                            tree.rejected_resources().any(|candidate| {
                                key.as_ref()
                                    .zip(candidate.authored_instance_key())
                                    .is_some_and(|(a, b)| a.same_source_instance(&b))
                            })
                        });
                    if rejected {
                        continue;
                    }
                    if let (Some(owner), Some(inputs)) =
                        (selected, expanded_validation_inputs.as_ref())
                    {
                        let admission = inputs.admit_owner(
                            conversion_validation,
                            owner,
                            carina_core::validation::admission::attributes::SlotPrechecks::Reported(
                                &binding_use_report,
                            ),
                            self.provider_context,
                        );
                        if let Some(outcome) = admission_or_diagnostic(
                            doc,
                            owner.type_location(),
                            admission,
                            &mut diagnostics,
                        ) {
                            self.render_resource_admission(
                                doc,
                                owner,
                                &owner.values(),
                                None,
                                true,
                                &authored_calls,
                                inputs.configuration.report(),
                                outcome,
                                &binding_error_sinks,
                                &pending_resource_sinks,
                                &provider_validation_deduplicator,
                                &prior_diagnostics,
                                &mut diagnostics,
                            );
                        }
                    } else {
                        #[cfg(feature = "test-utils")]
                        replay_coverage::reached(AdmissionPath::Relative);
                        let (projection, has_semantic_values) =
                            select_resource_projection(rref, semantic_tree.as_ref(), tree);
                        let Some(projection) = projection_or_diagnostic(
                            doc,
                            rref.id(),
                            rref.type_location(),
                            projection,
                            &mut diagnostics,
                        ) else {
                            continue;
                        };
                        let values = projection.into_values();
                        let evaluated_values = if let Some(source) = &evaluated_buffer_tree {
                            let Some(projection) = projection_or_diagnostic(
                                doc,
                                rref.id(),
                                rref.type_location(),
                                rref.project_values(source),
                                &mut diagnostics,
                            ) else {
                                continue;
                            };
                            Some(projection.into_values())
                        } else {
                            None
                        };
                        let slot_report = match expression_report.slot_admission() {
                            Ok(report) => report,
                            Err(error) => {
                                diagnostics.extend(render_merged(
                                    doc,
                                    &carina_core::parser::Located::new(
                                        rref.type_location().clone(),
                                        (),
                                    ),
                                    DiagnosticSeverity::ERROR,
                                    error.to_string(),
                                ));
                                continue;
                            }
                        };
                        let inputs = select_admission_inputs(
                            rref,
                            &values,
                            &slot_report,
                            carina_core::validation::admission::attributes::SlotPrechecks::Reported(
                                &binding_use_report,
                            ),
                        );
                        match carina_core::validation::admission::attributes::ResourceAdmissionRequest::new(rref, rref.quoted_string_attrs(), inputs, ValidationEvaluation::relative_static(), &binding_index, self.provider_context) {
                            Ok(request) => {
                                let outcome = conversion_validation.admit_resource(request);
                                self.render_resource_admission(doc, rref, &values, evaluated_values.as_ref(), has_semantic_values, &authored_calls, expression_report, outcome, &binding_error_sinks, &pending_resource_sinks, &provider_validation_deduplicator, &prior_diagnostics, &mut diagnostics);
                            }
                            Err(error) => diagnostics.extend(render_merged(doc, &carina_core::parser::Located::new(rref.type_location().clone(), ()), DiagnosticSeverity::ERROR, error.to_string())),
                        }
                    }
                }
            }
            // Keep distinct findings for instances of one declaration (loop
            // elements, module instances rendered in the module's own file),
            // presenting an identical finding once.
            let mut resource_diagnostics = Vec::new();
            for diagnostic in diagnostics.drain(resource_diagnostics_start..) {
                if !resource_diagnostics.contains(&diagnostic) {
                    resource_diagnostics.push(diagnostic);
                }
            }
            diagnostics.extend(resource_diagnostics);

            if let Some(inputs) = &expanded_validation_inputs {
                if let Ok(report) = inputs.configuration.report().slot_admission() {
                    conversion_validation
                        .admit_configuration(report, carina_core::validation::FindingSubject::Root);
                }

                let remaining = conversion_validation.admit_remaining_resources(
                    inputs.configuration,
                    &inputs.binding_index,
                    self.provider_context,
                    carina_core::validation::admission::attributes::SlotPrechecks::Reported(
                        &binding_use_report,
                    ),
                );
                if let Err(error) = remaining {
                    diagnostics.push(Diagnostic {
                        severity: Some(DiagnosticSeverity::ERROR),
                        message: error.to_string(),
                        source: Some("carina".into()),
                        ..Default::default()
                    });
                }
            }
            if authored_tree.is_some() {
                let remaining = conversion_validation.admit_remaining_resources(
                    pre_expansion_configuration.judged(),
                    &binding_index,
                    self.provider_context,
                    carina_core::validation::admission::attributes::SlotPrechecks::Reported(
                        &binding_use_report,
                    ),
                );
                if let Err(error) = remaining {
                    diagnostics.push(Diagnostic {
                        severity: Some(DiagnosticSeverity::ERROR),
                        message: error.to_string(),
                        source: Some("carina".into()),
                        ..Default::default()
                    });
                }
            }
            // Check the current buffer's attributes against directory-wide
            // binding authority while keeping diagnostics owned by this file.
            diagnostics.extend(self.check_attributes_blocks(
                doc,
                (parsed, tree),
                &semantic_view,
                &binding_index,
                &known_bindings,
                conversion_validation,
            ));
            if let Some(base) = base_path {
                self.check_imported_attribute_values(
                    pre_expansion_input,
                    base,
                    &overrides,
                    conversion_validation,
                );
            }

            diagnostics.extend(self.check_exports_blocks(
                doc,
                parsed,
                tree,
                &semantic_view,
                &export_value_bindings,
                (expanded_graph, conversion_validation),
            ));

            if let (Some(configuration), Some(tree)) =
                (expanded_configuration.as_ref(), expanded_analysis.as_ref())
            {
                diagnostics.extend(self.check_inferred_export_types(
                    doc,
                    configuration.judged(),
                    tree,
                ));
            } else if merged
                .or(if base_path.is_none() {
                    Some(parsed)
                } else {
                    None
                })
                .is_some()
            {
                diagnostics.extend(self.check_inferred_export_types(
                    doc,
                    pre_expansion_configuration.judged(),
                    preferred_tree,
                ));
            }

            // Unused `let` detection. When a directory parse is available,
            // run the core check against its authored view (so references
            // from sibling files count as usage) and filter the result to bindings
            // declared in the current file — the LSP warning surface is
            // per-document. With no base path, parse the current buffer through
            // the same authored-view constructor. A failed directory parse must
            // not fall back to that buffer-only view because it cannot see uses
            // from sibling files.
            let unused_binding_names: Vec<String> = match (merged_result.as_ref(), base_path) {
                (Some(result), _) => {
                    let current_file_bindings: HashSet<String> = parsed
                        .iter_all_resources()
                        .filter_map(|rref| rref.binding().map(str::to_string))
                        .collect();
                    carina_core::validation::check_unused_bindings_with_identity_requirements(
                        &result.directory.authored_bindings,
                        &self.schemas,
                    )
                    .into_iter()
                    .filter(|b| current_file_bindings.contains(b))
                    .collect()
                }
                (None, None) => carina_core::config_loader::AuthoredBindingView::parse_file_source(
                    &text,
                    current_file_path.unwrap_or_else(|| doc.source_file()),
                    self.provider_context.catalog(),
                )
                .map(|view| {
                    carina_core::validation::check_unused_bindings_with_identity_requirements(
                        &view,
                        &self.schemas,
                    )
                })
                .unwrap_or_default(),
                (None, Some(_)) => Vec::new(),
            };
            diagnostics.extend(self.unused_binding_diagnostics(
                doc,
                preferred_tree,
                unused_binding_names,
            ));

            // Surface unused-for-binding warnings (recorded in parsed.warnings by
            // the parser) as LSP diagnostics. Other ParseWarnings (e.g. the
            // upstream_state "validate does not inspect" note) are informational
            // context meant for CLI output only and are not elevated here.
            diagnostics.extend(self.check_unused_for_bindings(doc));
            diagnostics.extend(self.check_single_quoted_interpolation_warnings(doc));

            // Check for unknown attributes on resource references (typo detection)
            diagnostics.extend(self.check_resource_ref_attributes(
                doc,
                preferred_tree,
                &binding_index,
            ));
        }

        // Check for duplicate attribute keys by parsing this document's source.
        // Invalid source yields no duplicate warnings; its parse error is reported above.
        diagnostics.extend(self.check_duplicate_attrs(doc));

        // Check for direct calls to pipe-preferred functions
        diagnostics.extend(self.check_pipe_preferred_direct_calls(doc));

        // Check for non-snake_case binding names
        diagnostics.extend(self.check_non_snake_case_bindings(doc));

        diagnostics
    }
}

impl DiagnosticEngine {
    /// Construct diagnostics backed by one loaded-provider snapshot.
    pub fn new(loaded_providers: Arc<LoadedProviderSnapshot>, provider_names: Vec<String>) -> Self {
        Self::new_with_known_providers(loaded_providers, provider_names, HashSet::new())
    }

    /// Construct diagnostics for the orphaned-file fallback with no loaded
    /// providers. This path deliberately cannot mint provider-schema inference
    /// evidence.
    pub fn without_loaded_provider_schemas(environment: carina_core::EnvironmentSnapshot) -> Self {
        let schemas = Arc::new(SchemaRegistry::new());
        Self {
            schemas: Arc::clone(&schemas),
            loaded_providers: None,
            directory_providers: None,
            provider_names: Vec::new(),
            known_provider_names: HashSet::new(),
            factories: Arc::new(Vec::new()),
            configuration_factories: Vec::new(),
            provider_errors: HashMap::new(),
            provider_context: DiagnosticProviderContext::Unloaded(Arc::new(
                carina_core::parser::ProviderContext::new(environment),
            )),
        }
    }

    pub(crate) fn new_with_known_providers(
        loaded_providers: Arc<LoadedProviderSnapshot>,
        provider_names: Vec<String>,
        known_provider_names: HashSet<String>,
    ) -> Self {
        let schemas = loaded_providers.schemas().schemas_arc();
        let factories = loaded_providers.factories_arc();
        let provider_context =
            DiagnosticProviderContext::Loaded(loaded_providers.provider_context().clone());
        Self {
            schemas,
            loaded_providers: Some(loaded_providers),
            directory_providers: None,
            provider_names,
            known_provider_names,
            factories,
            configuration_factories: Vec::new(),
            provider_errors: HashMap::new(),
            provider_context,
        }
    }

    pub fn schema_count(&self) -> usize {
        self.schemas.len()
    }

    #[cfg(test)]
    pub(crate) fn schemas(&self) -> &Arc<SchemaRegistry> {
        &self.schemas
    }

    /// Host-owned resources retain their catalog; configuration still needs
    /// the native factory's declaration and semantic admission hook.
    pub(crate) fn with_configuration_factory(mut self, factory: Box<dyn ProviderFactory>) -> Self {
        self.configuration_factories.push(factory);
        self
    }

    pub fn with_provider_errors(mut self, errors: HashMap<String, String>) -> Self {
        self.provider_errors = errors;
        self
    }

    pub(crate) fn with_directory_providers(
        mut self,
        directory: PathBuf,
        providers: Vec<ProviderConfig<ParserPlaceholder>>,
    ) -> Self {
        self.directory_providers = Some(DirectoryProviderDeclarations {
            directory,
            providers: providers
                .iter()
                .map(ProviderConfig::loading_projection)
                .collect(),
        });
        self
    }

    #[cfg(test)]
    fn with_run_for_test<T>(&self, produce: impl FnOnce(&DiagnosticRun<'_>) -> T) -> T {
        carina_core::validation::deferred_types::with_session_for_test(
            &self.provider_context,
            |session| {
                produce(&DiagnosticRun {
                    engine: self,
                    provider_context: session,
                    open_sources: &[],
                    source_snapshot: None,
                    analysis_sources: &RefCell::default(),
                    routed_findings: &RefCell::default(),
                })
            },
        )
    }

    /// Analyze an open document in its directory context.
    ///
    /// `current_file_path` is the document's full path. It is the sole source
    /// of file identity; the directory and basename used for merged parsing
    /// are derived from it rather than inferred from buffer contents.
    pub fn analyze(
        &self,
        raw: &crate::document::Document,
        current_file_path: Option<&Path>,
    ) -> Vec<Diagnostic> {
        self.analyze_with_open_documents(raw, current_file_path, &[])
    }

    /// Analyze against a snapshot of the open editor buffers, including imported
    /// module sources used for authored diagnostic locations.
    pub fn analyze_with_open_documents(
        &self,
        raw: &crate::document::Document,
        current_file_path: Option<&Path>,
        open_documents: &[&crate::document::Document],
    ) -> Vec<Diagnostic> {
        let open_sources = open_documents
            .iter()
            .map(|doc| (doc.source_file().to_path_buf(), doc.source_snapshot()))
            .collect::<Vec<_>>();
        self.analyze_with_open_sources(raw, current_file_path, &open_sources)
    }

    /// Analyze the current document and route instantiated findings to
    /// their authored files. Dirty module buffers suppress routed findings.
    /// Results iterate in file-path order.
    pub fn analyze_document_set(
        &self,
        raw: &crate::document::Document,
        current_file_path: Option<&Path>,
        open_documents: &[&crate::document::Document],
    ) -> BTreeMap<PathBuf, Vec<Diagnostic>> {
        let open_sources = open_documents
            .iter()
            .map(|doc| (doc.source_file().to_path_buf(), doc.source_snapshot()))
            .collect::<Vec<_>>();
        self.analyze_document_set_with_open_sources(raw, current_file_path, &open_sources)
    }

    pub(crate) fn analyze_with_open_sources(
        &self,
        raw: &crate::document::Document,
        current_file_path: Option<&Path>,
        open_sources: &[(PathBuf, Arc<str>)],
    ) -> Vec<Diagnostic> {
        self.analyze_document_snapshot(raw, current_file_path, open_sources)
            .into_documents()
            .remove(raw.source_file())
            .unwrap_or_default()
    }

    pub(crate) fn analyze_document_set_with_open_sources(
        &self,
        raw: &crate::document::Document,
        current_file_path: Option<&Path>,
        open_sources: &[(PathBuf, Arc<str>)],
    ) -> BTreeMap<PathBuf, Vec<Diagnostic>> {
        self.analyze_document_snapshot(raw, current_file_path, open_sources)
            .into_documents()
    }

    pub(crate) fn analyze_document_snapshot(
        &self,
        raw: &crate::document::Document,
        current_file_path: Option<&Path>,
        open_sources: &[(PathBuf, Arc<str>)],
    ) -> DocumentDiagnostics {
        #[cfg(test)]
        ANALYZED_DOCUMENTS.with(|paths| paths.borrow_mut().push(raw.source_file().to_path_buf()));
        let single = |diagnostics: Vec<Diagnostic>| DocumentDiagnostics {
            documents: BTreeMap::from([(
                raw.source_file().to_path_buf(),
                diagnostics
                    .into_iter()
                    .map(|diagnostic| AnalyzedDiagnostic { diagnostic })
                    .collect(),
            )]),
            ..Default::default()
        };
        let doc = match raw.for_diagnostics() {
            Some(doc) => doc,
            None => return single(buffer::render_document_parse_errors(raw)),
        };
        let source_snapshot = match directory_source_snapshot(&doc, current_file_path, open_sources)
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                return single(vec![Diagnostic {
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some("carina".into()),
                    message: error.to_string(),
                    ..Default::default()
                }]);
            }
        };
        let context = self.catalog_for_public_document(&doc, current_file_path, &source_snapshot);
        let reparsed;
        let doc = if doc.provider_context().custom_types_loaded() && !context.custom_types_loaded()
        {
            reparsed = crate::document::Document::new_with_path(
                doc.text(),
                doc.source_file().to_path_buf(),
                Arc::new(context.clone()),
            );
            match reparsed.for_diagnostics() {
                Some(doc) => doc,
                None => return single(buffer::render_document_parse_errors(&reparsed)),
            }
        } else {
            doc
        };
        let routed_findings = RefCell::default();
        let analysis_sources = RefCell::default();
        let terminal =
            carina_core::validation::deferred_types::TypeCheckSession::run(&context, |session| {
                DiagnosticRun {
                    engine: self,
                    provider_context: session,
                    open_sources,
                    source_snapshot: Some(&source_snapshot),
                    analysis_sources: &analysis_sources,
                    routed_findings: &routed_findings,
                }
                .collect_diagnostics(&doc, current_file_path)
            });
        let mut report = routed_findings.into_inner();
        report.insert(
            raw.source_file().to_path_buf(),
            Self::publish_type_diagnostics(terminal, &doc),
        );
        DocumentDiagnostics {
            documents: {
                report
                    .into_iter()
                    .map(|(path, diagnostics)| {
                        let diagnostics = diagnostics
                            .into_iter()
                            .map(|diagnostic| AnalyzedDiagnostic { diagnostic })
                            .collect();
                        (path, diagnostics)
                    })
                    .collect()
            },
            imported_directories: analysis_sources
                .into_inner()
                .imported_directories()
                .into_iter()
                .chain(
                    self.directory_providers
                        .as_ref()
                        .map(|scope| PathIdentity::new(&scope.directory)),
                )
                .collect(),
        }
    }

    pub(crate) fn catalog_for_document(
        &self,
        doc: &crate::document::Document,
        current_file_path: Option<&Path>,
    ) -> carina_core::parser::ProviderContext {
        match doc.for_diagnostics() {
            Some(doc) => {
                let snapshot =
                    directory_source_snapshot(&doc, current_file_path, &[]).unwrap_or_default();
                self.catalog_for_public_document(&doc, current_file_path, &snapshot)
            }
            None => carina_core::parser::ProviderContext::new(
                doc.provider_context().environment.clone(),
            ),
        }
    }

    fn catalog_for_public_document(
        &self,
        doc: &Document,
        current_file_path: Option<&Path>,
        source_snapshot: &carina_core::config_loader::SourceOverrides,
    ) -> carina_core::parser::ProviderContext {
        let mut context = match current_file_path.and_then(Path::parent) {
            Some(directory) => carina_core::paths::ResolvedPath::new(directory)
                .ok()
                .and_then(|directory| self.directory_catalog(doc, &directory, source_snapshot))
                .unwrap_or_else(|| {
                    if let Some(scope) = &self.directory_providers
                        && PathIdentity::new(&scope.directory) == PathIdentity::new(directory)
                    {
                        // A resource edit may break declaration parsing without
                        // invalidating this directory's loaded provider snapshot.
                        self.catalog_for_provider_declarations(&scope.providers)
                    } else {
                        carina_core::parser::ProviderContext::new(
                            doc.provider_context().environment.clone(),
                        )
                    }
                }),
            None => (*self.provider_context).clone(),
        };
        context.environment = doc.provider_context().environment.clone();
        context
    }

    fn publish_type_diagnostics(
        terminal: carina_core::validation::deferred_types::ProviderTypeCheckResult<Vec<Diagnostic>>,
        doc: &Document,
    ) -> Vec<Diagnostic> {
        let mut sink = LspTypeCheckSink {
            doc,
            diagnostics: Vec::new(),
        };
        let mut diagnostics = terminal.publish(&mut sink);
        diagnostics.extend(sink.diagnostics);
        diagnostics
    }

    /// Successful directory discovery establishes a loaded catalog, including
    /// when no providers are declared. Only failed owners make it partial.
    fn directory_catalog(
        &self,
        doc: &Document,
        directory: &carina_core::paths::ResolvedPath,
        source_snapshot: &carina_core::config_loader::SourceOverrides,
    ) -> Option<carina_core::parser::ProviderContext> {
        let mut providers = Vec::new();
        for (file, source) in source_snapshot.directory_sources(directory).ok()? {
            providers.extend(
                carina_core::parser::parse_provider_factory_declarations(
                    &source,
                    &file.source_label(),
                    doc.provider_context(),
                )
                .ok()?,
            );
        }
        Some(self.catalog_for_provider_declarations(&providers))
    }

    /// Apply the same default-provider failure policy to freshly parsed
    /// declarations and the declarations retained with an exact-directory state.
    fn catalog_for_provider_declarations(
        &self,
        providers: &[carina_core::parser::ProviderLoadingConfig],
    ) -> carina_core::parser::ProviderContext {
        let mut loaded = self
            .provider_names
            .iter()
            .cloned()
            .chain(
                self.factories
                    .iter()
                    .map(|factory| factory.name().to_string()),
            )
            .chain(
                self.schemas
                    .iter()
                    .map(|(provider, _, _, _)| provider.to_string()),
            )
            .collect::<HashSet<_>>();
        if providers.iter().any(|provider| {
            provider.name() == carina_provider_mock::BUILTIN_PROVIDER_NAME
                && provider.source().is_none()
        }) {
            loaded.insert(carina_provider_mock::BUILTIN_PROVIDER_NAME.to_string());
        }
        let failed = carina_core::parser::unavailable_provider_kinds(
            providers,
            &loaded,
            &self.provider_errors,
        );
        let mut catalog = (*self.provider_context).clone();
        let loaded_catalog = self
            .loaded_providers
            .as_ref()
            .map(|snapshot| snapshot.provider_context().custom_types.clone())
            .unwrap_or_else(|| {
                carina_core::provider::provider_custom_types_from_factories(Arc::new(Vec::new()))
            });
        catalog.custom_types = loaded_catalog.with_failed_providers(failed);
        catalog
    }
}

/// Build a `Diagnostic` for a failed direct `Enum` attribute validation,
/// carrying the structured candidate list on `Diagnostic.data` and a
/// range over the offending value text. Returns `None` when validation
/// passed, when the value range can't be located (block-syntax,
/// missing value), or when the failing error isn't an enum-variant
/// shape (e.g. a `TypeMismatch` from a non-string `Value`).
///
/// See #2309. The structured payload is consumed by
/// [`crate::code_action::code_actions_for_diagnostic`].
fn build_enum_diagnostic<D, B: BindingAddress>(
    error: Option<&TypeError>,
    attr_name: &str,
    is_quoted_literal: bool,
    doc: &Document,
    resource: &carina_core::parser::AnalysisResourceRef<
        '_,
        ParserPlaceholder,
        ParserPlaceholder,
        D,
        B,
    >,
) -> Option<Diagnostic>
where
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    let tagged = error?.clone().with_attribute(attr_name);
    // Reshape into the shape-mismatch diagnostic when the value came
    // from a quoted string literal — mirrors CLI behavior (#2094).
    let reshaped = if is_quoted_literal {
        tagged.into_string_literal_diagnostic()
    } else {
        tagged
    };
    // Non-enum shape errors keep the generic type-validation wording.
    crate::code_action::enum_diagnostic_data_for_error(&reshaped)?;
    let finding = carina_core::parser::Located::new(
        resource
            .attribute_value_location(attr_name, &carina_core::schema::FieldPath::new())
            .clone(),
        reshaped,
    );
    render_schema_diagnostic(
        doc,
        &finding,
        resource.replaceable_attribute_value(attr_name),
    )
}

fn is_duplicate_list_error(error: &TypeError) -> bool {
    match error {
        TypeError::AttributePrefix(_error) => false,
        TypeError::DuplicateListElement {
            value: _,
            index: _,
            first_index: _,
            attribute: _,
        } => true,
        TypeError::ListItemError { inner, index: _ }
        | TypeError::MapKeyError { inner, key: _ }
        | TypeError::MapValueError { inner, key: _ }
        | TypeError::StructFieldError { inner, field: _ } => is_duplicate_list_error(inner),
        TypeError::TypeMismatch { types: _ }
        | TypeError::BindingShadowsEnumMember(_)
        | TypeError::InvalidEnumVariant {
            value: _,
            value_kind: _,
            attribute: _,
            type_name: _,
            expected: _,
        }
        | TypeError::PatternMismatch {
            value: _,
            pattern: _,
            attribute: _,
            type_name: _,
        }
        | TypeError::LengthOutOfRange {
            value: _,
            length: _,
            min: _,
            max: _,
            attribute: _,
            type_name: _,
        }
        | TypeError::ValueOutOfRange {
            value: _,
            bounds: _,
            attribute: _,
            type_name: _,
        }
        | TypeError::StringLiteralExpectedEnum {
            user_typed: _,
            attribute: _,
            type_name: _,
            expected: _,
            extra_message: _,
        }
        | TypeError::ValidationFailed { message: _ }
        | TypeError::Knowledge {
            error: _,
            attribute: _,
        }
        | TypeError::Reference {
            error: _,
            attribute: _,
        }
        | TypeError::CustomTypeValidation {
            error: _,
            attribute: _,
        }
        | TypeError::ResourceValidationFailed {
            message: _,
            attribute: _,
        }
        | TypeError::MissingRequired { name: _ }
        | TypeError::FieldGroupViolation { path: _, group: _ }
        | TypeError::ReadOnlyAttribute { name: _ }
        | TypeError::UnknownAttribute {
            name: _,
            suggestion: _,
        }
        | TypeError::UnknownStructField {
            struct_name: _,
            field: _,
            suggestion: _,
        }
        | TypeError::UnionStructMismatch {
            reason: _,
            supplied_fields: _,
            alternatives: _,
        }
        | TypeError::UnionAlternativesMismatch { failures: _ }
        | TypeError::BlockSyntaxNotAllowed { attribute: _ } => false,
    }
}

/// Structured schema data is decoration on a location-rendered finding; it
/// never selects the range. Only replaceable parser tokens get quick fixes.
fn render_schema_diagnostic(
    doc: &Document,
    finding: &carina_core::parser::Located<TypeError>,
    replaceable: Option<&carina_core::parser::DeclarationLocation>,
) -> Option<Diagnostic> {
    let severity = if is_duplicate_list_error(finding.detail()) {
        DiagnosticSeverity::ERROR
    } else {
        DiagnosticSeverity::WARNING
    };
    let mut diagnostic = render_merged(doc, finding, severity, finding.detail().to_string())?;
    if replaceable == Some(finding.location())
        && let Some(data) = crate::code_action::enum_diagnostic_data_for_error(finding.detail())
    {
        diagnostic.data = Some(serde_json::to_value(data).expect("EnumDiagnosticData serialize"));
    }
    Some(diagnostic)
}

fn decorate_schema_diagnostic(diagnostic: &mut Diagnostic, error: &carina_core::schema::TypeError) {
    if let Some(data) = crate::code_action::enum_diagnostic_data_for_error(error) {
        diagnostic.data = Some(serde_json::to_value(data).expect("EnumDiagnosticData serialize"));
    }
}

fn publish_prefix_rejections<X, D, B: BindingAddress>(
    doc: &Document,
    configuration: &PrefixCanonicalized<'_, carina_core::parser::retained::JudgedFile<'_, X, D, B>>,
    diagnostics: &mut Vec<Diagnostic>,
) where
    X: carina_core::parser::ExportParamLike<ParserPlaceholder, B>,
    D: carina_core::parser::DeferredForPhaseTraversal<ParserPlaceholder, ParserPlaceholder, B>,
{
    for error in configuration.rejections() {
        publish_prefix_finding(doc, error.owner(), error.diagnostic_message(), diagnostics);
    }
}
fn publish_prefix_finding(
    doc: &Document,
    owner: &carina_core::finding::FindingOwner,
    message: String,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let location = owner.location_in(doc.source_file());
    if let Some(location) = location
        && let Some(diagnostic) = render_merged(
            doc,
            &carina_core::parser::Located::new(location.clone(), ()),
            DiagnosticSeverity::ERROR,
            message,
        )
        && !diagnostics.contains(&diagnostic)
    {
        diagnostics.push(diagnostic);
    }
}
