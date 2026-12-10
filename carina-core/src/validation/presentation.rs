//! The consuming presentation boundary for authored validation findings.

use super::ResourceAdmissionFinding;
use crate::identifier::{CanonicalResource, PrefixCanonicalized};
use crate::parser::retained::ExpressionReport;
use crate::resource::BindingAddress;

/// Context supplied by the owner of a validation pass, before presentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FindingSubject {
    #[default]
    Root,
    Module(String),
}

impl FindingSubject {
    pub(crate) fn prefix(&self, message: &str) -> String {
        match self {
            Self::Root => message.to_owned(),
            Self::Module(prefix) => message
                .lines()
                .map(|line| format!("{prefix}: {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// Distinguishes a stopping ordinary error from a preserved notice.
#[derive(Clone, Copy)]
pub enum ClientFindingKind {
    Error,
    Notice,
}
/// An application's ordinary error type. ConversionError deliberately does
/// not implement this trait; it can enter presentation only through Conversion.
pub trait ValidationClientError: std::fmt::Debug + std::fmt::Display {
    fn kind(&self) -> ClientFindingKind;
}
/// An ordinary error type whose values always stop validation, unlike notices.
pub trait ValidationClientFailure: ValidationClientError {}
impl ValidationClientError for std::convert::Infallible {
    fn kind(&self) -> ClientFindingKind {
        match *self {}
    }
}

/// Every diagnostic consumer receives both alternatives through this enum.
#[derive(Debug)]
pub enum OrdinaryFinding<E: ValidationClientError = std::convert::Infallible> {
    Resource(Box<ResourceAdmissionFinding>),
    Client(Box<E>),
}
impl<E: ValidationClientError> std::fmt::Display for OrdinaryFinding<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resource(finding) => write!(f, "{finding}"),
            Self::Client(finding) => write!(f, "{finding}"),
        }
    }
}

#[derive(Debug)]
pub enum PresentedFinding<E: ValidationClientError = std::convert::Infallible> {
    Ordinary(OrdinaryFinding<E>),
    Conversion(PresentedConversion),
    FunctionPromise(crate::parser::Located<crate::parser::retained::FunctionTypePromise>),
}

/// Insert source-ordered promise diagnostics without reordering existing findings.
/// Clients supply their rendered file and start position, including UTF-16 editor
/// positions. A file-only finding still counts as that file's last diagnostic;
/// findings without a file are appended at the end.
pub fn merge_function_promise_diagnostics<T, F: Ord, P: Ord>(
    ordinary: Vec<T>,
    promises: Vec<T>,
    position: impl Fn(&T) -> Option<(F, Option<P>)>,
) -> Vec<T> {
    if promises.is_empty() {
        return ordinary;
    }
    let positions: Vec<_> = ordinary.iter().map(&position).collect();
    let mut promises: Vec<_> = promises
        .into_iter()
        .map(|finding| (position(&finding), finding))
        .collect();
    promises.sort_by(|a, b| a.0.cmp(&b.0));
    let mut merged = Vec::with_capacity(ordinary.len() + promises.len());
    let mut before: Vec<Vec<T>> = (0..=ordinary.len()).map(|_| Vec::new()).collect();
    for (location, finding) in promises {
        let index = location
            .and_then(|(file, start)| {
                positions
                    .iter()
                    .position(|other| {
                        other.as_ref().is_some_and(|(path, point)| {
                            *path == file
                                && point
                                    .as_ref()
                                    .zip(start.as_ref())
                                    .is_some_and(|(point, start)| point > start)
                        })
                    })
                    .or_else(|| {
                        positions
                            .iter()
                            .rposition(|other| {
                                other.as_ref().is_some_and(|(path, _)| *path == file)
                            })
                            .map(|last| last + 1)
                    })
            })
            .unwrap_or(ordinary.len());
        before[index].push(finding);
    }
    for (index, finding) in ordinary.into_iter().enumerate() {
        merged.append(&mut before[index]);
        merged.push(finding);
    }
    merged.append(before.last_mut().expect("the final insertion bucket"));
    merged
}

/// A conversion after the validation report's consuming exit.
#[derive(Debug, Clone)]
pub struct PresentedConversion {
    error: crate::ConversionError,
    subject: FindingSubject,
    message: String,
    human: String,
}

impl PresentedConversion {
    fn new(error: crate::ConversionError) -> Self {
        let subject = error.subject().clone();
        let message = subject.prefix(&error.diagnostic_message());
        let human = crate::parser::Located::new(error.location().clone(), &message).to_string();
        Self {
            error,
            subject,
            message,
            human,
        }
    }

    pub fn error(&self) -> &crate::ConversionError {
        &self.error
    }
    pub fn subject(&self) -> &FindingSubject {
        &self.subject
    }
    pub fn message(&self) -> &str {
        &self.message
    }
    pub fn location(&self) -> &crate::parser::DeclarationLocation {
        self.error.location()
    }
    pub fn code(&self) -> &'static str {
        self.error.kind().code()
    }
}

impl std::fmt::Display for PresentedConversion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.human)
    }
}

impl<E: ValidationClientError> PresentedFinding<E> {
    pub fn resource_id(&self) -> Option<&crate::resource::ResourceId> {
        match self {
            Self::Ordinary(OrdinaryFinding::Resource(finding)) => finding.resource_id(),
            Self::Ordinary(OrdinaryFinding::Client(_))
            | Self::Conversion(_)
            | Self::FunctionPromise(_) => None,
        }
    }
    pub fn location(&self) -> Option<&crate::parser::DeclarationLocation> {
        match self {
            Self::Ordinary(OrdinaryFinding::Resource(finding)) => finding.location(),
            Self::Ordinary(OrdinaryFinding::Client(_)) => None,
            Self::Conversion(finding) => Some(finding.location()),
            Self::FunctionPromise(finding) => Some(finding.location()),
        }
    }
    pub fn message(&self) -> String {
        match self {
            Self::Ordinary(OrdinaryFinding::Resource(finding)) => finding.message(),
            Self::Ordinary(OrdinaryFinding::Client(finding)) => finding.to_string(),
            Self::Conversion(finding) => finding.message().to_owned(),
            Self::FunctionPromise(finding) => finding.detail().to_string(),
        }
    }
}

impl<E: ValidationClientError> std::fmt::Display for PresentedFinding<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ordinary(finding) => write!(f, "{finding}"),
            Self::Conversion(finding) => write!(f, "{finding}"),
            Self::FunctionPromise(finding) => write!(f, "{finding}"),
        }
    }
}

/// Findings which have already crossed the report's one consuming exit.
///
/// ```compile_fail,E0277
/// use carina_core::validation::PresentedFindings;
/// fn ordinary_string(findings: PresentedFindings) -> String { format!("{findings}") }
/// ```
#[derive(Debug)]
pub struct PresentedFindings<E: ValidationClientError = std::convert::Infallible>(
    Vec<PresentedFinding<E>>,
);

impl<E: ValidationClientError> PresentedFindings<E> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn iter(&self) -> std::slice::Iter<'_, PresentedFinding<E>> {
        self.0.iter()
    }
}
impl<E: ValidationClientError> IntoIterator for PresentedFindings<E> {
    type Item = PresentedFinding<E>;
    type IntoIter = std::vec::IntoIter<PresentedFinding<E>>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
/// An unpresented report cannot expose just its ordinary channel.
///
/// ```compile_fail,E0599
/// use carina_core::validation::ResourceValidationReport;
/// fn omit_conversions(report: ResourceValidationReport) { let _ = report.ordinary(); }
/// ```
/// ```compile_fail,E0277
/// use carina_core::{ConversionError, validation::ResourceAdmissionFinding};
/// fn ordinary(error: ConversionError) -> ResourceAdmissionFinding { error.into() }
/// ```
/// ```compile_fail,E0277
/// use carina_core::{ConversionError, validation::OrdinaryFinding};
/// fn ordinary(error: ConversionError) { let _ = OrdinaryFinding::Client(Box::new(error)); }
/// ```
pub struct ResourceValidationReport<E: ValidationClientError = std::convert::Infallible> {
    ordinary: Vec<(FindingSubject, OrdinaryFinding<E>)>,
    conversions: crate::ConversionFindings,
    promises: Vec<crate::parser::Located<crate::parser::retained::FunctionTypePromise>>,
}

impl<E: ValidationClientError> std::fmt::Debug for ResourceValidationReport<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceValidationReport")
            .field("ordinary_count", &self.ordinary.len())
            .field("conversions", &self.conversions)
            .finish()
    }
}
impl<E: ValidationClientError> ResourceValidationReport<E> {
    /// The only exit for validation findings, including their complete context.
    pub fn into_presented(self) -> PresentedFindings<E> {
        let mut findings = self
            .ordinary
            .into_iter()
            .map(|(subject, finding)| {
                let finding = match (subject, finding) {
                    (FindingSubject::Root, finding) => finding,
                    (FindingSubject::Module(prefix), OrdinaryFinding::Resource(finding)) => {
                        OrdinaryFinding::Resource(Box::new((*finding).with_context(&prefix)))
                    }
                    (FindingSubject::Module(_), OrdinaryFinding::Client(finding)) => {
                        OrdinaryFinding::Client(finding)
                    }
                };
                PresentedFinding::Ordinary(finding)
            })
            .collect::<Vec<_>>();
        findings.extend(
            self.conversions
                .into_findings()
                .into_iter()
                .map(|error| PresentedFinding::Conversion(PresentedConversion::new(error))),
        );
        findings.extend(
            self.promises
                .into_iter()
                .map(PresentedFinding::FunctionPromise),
        );
        PresentedFindings(findings)
    }
}
#[derive(Clone, Copy)]
pub struct OrdinaryFailure {
    _private: (),
}

#[derive(Clone)]
pub(super) enum AdmissionBoundary {
    Live,
    Preflight,
}

type ResourceAdmissionParts<'file, E, D, B> = (
    CanonicalResource<'file, E, D, B>,
    Result<
        Option<crate::identifier::PrefixAdmitted<crate::schema::ResourceValueValidation>>,
        crate::parser::retained::MissingEvidence,
    >,
);
pub struct ResourceAdmissionStep<'file, E, D, B: BindingAddress>
where
    D: crate::parser::DeferredForPhaseTraversal<
            crate::resource::ParserPlaceholder,
            crate::resource::ParserPlaceholder,
            B,
        >,
{
    resource: CanonicalResource<'file, E, D, B>,
    values: Result<
        Option<crate::identifier::PrefixAdmitted<crate::schema::ResourceValueValidation>>,
        crate::parser::retained::MissingEvidence,
    >,
}
impl<'file, E, D, B: BindingAddress> ResourceAdmissionStep<'file, E, D, B>
where
    D: crate::parser::DeferredForPhaseTraversal<
            crate::resource::ParserPlaceholder,
            crate::resource::ParserPlaceholder,
            B,
        >,
{
    pub fn into_parts(self) -> ResourceAdmissionParts<'file, E, D, B> {
        (self.resource, self.values)
    }
}

#[derive(PartialEq, Eq, Hash)]
struct AdmissionUse {
    declaration: Option<crate::parser::retained::SlotDeclarationId>,
    resource: crate::resource::ResourceId,
}
fn admission_use<D, B: BindingAddress>(
    resource: &crate::parser::AnalysisResourceRef<
        '_,
        crate::resource::ParserPlaceholder,
        crate::resource::ParserPlaceholder,
        D,
        B,
    >,
) -> (
    AdmissionUse,
    Option<crate::parser::retained::ProjectionGeneration>,
)
where
    D: crate::parser::DeferredForPhaseTraversal<
            crate::resource::ParserPlaceholder,
            crate::resource::ParserPlaceholder,
            B,
        >,
{
    (
        AdmissionUse {
            declaration: resource.authored_declaration_id().cloned(),
            resource: resource.id().clone(),
        },
        resource
            .authored_slots()
            .and_then(|slots| slots.projection_generation()),
    )
}

/// One owner for placement and sink findings in a document set.
/// Start with parser evidence; an empty throwaway owner is not a production API.
///
/// ```compile_fail,E0599
/// use carina_core::validation::ConversionValidation;
/// let ignored = ConversionValidation::<std::convert::Infallible>::default();
/// ```
pub struct ConversionValidation<E: ValidationClientError = std::convert::Infallible> {
    conversions: crate::ConversionFindings,
    coverage: crate::schema::value_validation::WalkCoverage,
    ordinary: Vec<(FindingSubject, OrdinaryFinding<E>)>,
    promises: Vec<crate::parser::Located<crate::parser::retained::FunctionTypePromise>>,
    reported_resource_slots: std::collections::HashSet<crate::parser::retained::ExpressionLocation>,
    // Work memo: NodeId diagnostic dedup cannot undo repeated provider callbacks.
    admitted_uses: std::collections::HashMap<
        AdmissionUse,
        Option<crate::parser::retained::ProjectionGeneration>,
    >,
}

impl<E: ValidationClientError> ConversionValidation<E> {
    fn empty() -> Self {
        Self {
            conversions: Default::default(),
            coverage: Default::default(),
            ordinary: Vec::new(),
            promises: Vec::new(),
            reported_resource_slots: Default::default(),
            admitted_uses: Default::default(),
        }
    }
}
impl<E: ValidationClientError> Extend<E> for ConversionValidation<E> {
    fn extend<T: IntoIterator<Item = E>>(&mut self, iter: T) {
        for error in iter {
            self.push(error);
        }
    }
}
impl<E: ValidationClientError> ConversionValidation<E> {
    /// These findings are presented at completion and cannot stop admission.
    pub fn include_function_promises(
        &mut self,
        findings: impl IntoIterator<
            Item = crate::parser::Located<crate::parser::retained::FunctionTypePromise>,
        >,
    ) {
        self.promises.extend(findings);
    }

    pub fn push(&mut self, error: E) {
        self.ordinary.push((
            FindingSubject::Root,
            OrdinaryFinding::Client(Box::new(error)),
        ));
    }
    pub fn client_findings(&self) -> impl Iterator<Item = &E> {
        self.ordinary
            .iter()
            .filter_map(|(_, finding)| match finding {
                OrdinaryFinding::Client(error) => Some(error.as_ref()),
                OrdinaryFinding::Resource(_) => None,
            })
    }
    pub fn fail(&mut self, error: E) -> OrdinaryFailure
    where
        E: ValidationClientFailure,
    {
        self.push(error);
        OrdinaryFailure { _private: () }
    }

    /// Collect placement findings already produced by the root Judge pass.
    pub fn for_directory<T>(parsed: &crate::config_loader::RootDirectoryParse<T>) -> Self {
        Self::new(parsed.parsed().expression_report())
    }

    /// Main's terminal provider-authority failure replaces ordinary errors;
    /// conversion evidence stays owned by this same run.
    pub fn replace_ordinary_error(&mut self, error: E) -> OrdinaryFailure
    where
        E: ValidationClientFailure,
    {
        self.ordinary.clear();
        self.fail(error)
    }

    /// Own static slot findings once across source and expanded judgements.
    /// The capability prevents inference-only reports from entering admission.
    pub fn admit_configuration<B: BindingAddress>(
        &mut self,
        report: crate::parser::retained::SlotAdmissionReport<'_, B>,
        subject: FindingSubject,
    ) {
        let findings = report
            .resource_slot_findings()
            .filter(|(location, _)| self.reported_resource_slots.insert((*location).clone()))
            .map(|(_, finding)| ResourceAdmissionFinding::from(finding.clone()))
            .collect::<Vec<_>>();
        self.ordinary(findings, subject);
    }

    /// The file produces its own bound resources; no unrelated tree can be paired.
    pub fn admitted_resources<'a, B, D, T>(
        &'a mut self,
        judged: &'a PrefixCanonicalized<'_, crate::parser::retained::JudgedFile<'_, T, D, B>>,
        bindings: &'a crate::binding_index::BindingIndex<'_, B>,
        session: &'a dyn super::deferred_types::ProviderTypeCheckContext,
        subject: FindingSubject,
    ) -> Result<
        impl Iterator<Item = ResourceAdmissionStep<'a, T, D, B>> + 'a,
        crate::parser::AnalysisTreeError,
    >
    where
        B: BindingAddress + 'a,
        T: crate::parser::ExportParamLike<crate::resource::ParserPlaceholder, B> + 'a,
        D: crate::parser::DeferredForPhaseTraversal<
                crate::resource::ParserPlaceholder,
                crate::resource::ParserPlaceholder,
                B,
            > + 'a,
    {
        self.include_in(judged.admission_report(), subject.clone());
        self.resource_steps(judged, bindings, session, subject, AdmissionBoundary::Live)
    }

    pub(super) fn resource_steps<'a, B, D, T>(
        &'a mut self,
        judged: &'a PrefixCanonicalized<'_, crate::parser::retained::JudgedFile<'_, T, D, B>>,
        bindings: &'a crate::binding_index::BindingIndex<'_, B>,
        session: &'a dyn super::deferred_types::ProviderTypeCheckContext,
        subject: FindingSubject,
        boundary: AdmissionBoundary,
    ) -> Result<
        impl Iterator<Item = ResourceAdmissionStep<'a, T, D, B>> + 'a,
        crate::parser::AnalysisTreeError,
    >
    where
        B: BindingAddress + 'a,
        T: crate::parser::ExportParamLike<crate::resource::ParserPlaceholder, B> + 'a,
        D: crate::parser::DeferredForPhaseTraversal<
                crate::resource::ParserPlaceholder,
                crate::resource::ParserPlaceholder,
                B,
            > + 'a,
    {
        let slot_report = judged
            .report()
            .slot_admission()
            .map_err(crate::parser::AnalysisTreeError::from)?;
        self.admit_configuration(slot_report, subject.clone());
        let resources = judged.analysis_tree()?.into_project_resources();
        match boundary {
            AdmissionBoundary::Live => self.include_in(judged.report(), subject.clone()),
            AdmissionBoundary::Preflight => {}
        }
        Ok(resources.map(move |resource| {
            let values = super::admission::attributes::ResourceAttributeInputs::for_resource(&resource,&slot_report)
                .and_then(|inputs| {
                    let request = super::admission::attributes::ResourceAdmissionRequest::new(
                        &resource,resource.quoted_string_attrs(),inputs,
                        super::admission::attributes::ValidationEvaluation::None,bindings,session,
                    )?;
                    let resource_subject = match &subject {
                        FindingSubject::Module(_module) => subject.clone(),
                        FindingSubject::Root => resource.module_source()
                            .and_then(crate::resource::ModuleSource::module_call)
                            .map_or(FindingSubject::Root, |module| FindingSubject::Module(module.module_call_path().calls().map(|call| format!("{} ({})",call.module_name,call.display_label())).collect::<Vec<_>>().join(" -> "))),
                    };
                    Ok(Some(self.coverage.in_subject(resource_subject, |coverage| match boundary {
                        AdmissionBoundary::Live => super::admission::attributes::resource_attribute_admissions(request,coverage),
                        AdmissionBoundary::Preflight => super::admission::attributes::resource_template_preflight_admissions(request,coverage),
                    }).values))
                });
            if let AdmissionBoundary::Live = boundary { self.record_admitted_resource(&resource); }
            ResourceAdmissionStep { resource, values }
        }))
    }

    pub fn ordinary_failure(&self) -> Option<OrdinaryFailure> {
        self.ordinary.iter().find_map(|(_, finding)| match finding {
            OrdinaryFinding::Resource(_) => Some(OrdinaryFailure { _private: () }),
            OrdinaryFinding::Client(error) => match error.kind() {
                ClientFindingKind::Error => Some(OrdinaryFailure { _private: () }),
                ClientFindingKind::Notice => None,
            },
        })
    }
    /// Check sibling uses whose ordinary findings are outside this document.
    /// This is needed to report an alias rejection at its defining document;
    /// it neither seals a scope nor supplies completion evidence.
    pub fn admit_remaining_resources<B, D, T>(
        &mut self,
        judged: &PrefixCanonicalized<'_, crate::parser::retained::JudgedFile<'_, T, D, B>>,
        bindings: &crate::binding_index::BindingIndex<'_, B>,
        session: &dyn super::deferred_types::ProviderTypeCheckContext,
        prechecks: super::admission::attributes::SlotPrechecks<'_>,
    ) -> Result<(), crate::parser::retained::MissingEvidence>
    where
        B: BindingAddress,
        T: crate::parser::ExportParamLike<crate::resource::ParserPlaceholder, B>,
        D: crate::parser::DeferredForPhaseTraversal<
                crate::resource::ParserPlaceholder,
                crate::resource::ParserPlaceholder,
                B,
            >,
    {
        let tree = judged
            .analysis_tree()
            .map_err(|error| crate::parser::retained::MissingEvidence::new(error.to_string()))?;
        for resource in tree.project_resources() {
            let carrying = match resource.authored_slots() {
                Some(slots) => slots.carries_conversion(judged.report())?,
                None => false,
            };
            if !carrying {
                continue;
            }
            let (identity, revision) = admission_use(resource);
            if self.admitted_uses.get(&identity).is_some_and(|admitted| {
                match (*admitted, revision) {
                    (Some(previous), Some(current)) => previous.latest(current) == previous,
                    (None, None) => true,
                    (Some(_), None) | (None, Some(_)) => false,
                }
            }) {
                continue;
            }
            self.walk_resource(resource, |coverage| {
                super::admission::attributes::unrendered_resource_conversion_admissions(
                    resource, bindings, session, prechecks, coverage,
                )
            })?;
            self.record_admitted_resource(resource);
        }
        Ok(())
    }

    /// Start a document run from parser-owned file evidence.
    pub fn for_file<X, D, B: BindingAddress>(
        file: &crate::parser::File<
            X,
            crate::resource::ParserPlaceholder,
            crate::resource::ParserPlaceholder,
            D,
            B,
        >,
    ) -> Self {
        Self::new(file.expression_report())
    }

    /// Start the editor's document-set run. The driver selects the authoritative
    /// directory or buffer report before collecting placements; the initial
    /// buffer must not register a second parse's NodeIds ahead of that choice.
    pub fn for_editor_source(_source: &crate::config_loader::ParsedSourceBuffer) -> Self {
        Self::empty()
    }

    /// Start an editor run whose source failed parsing and produced no judgement.
    /// Ordinary parse diagnostics still flow through this run's consuming exit.
    pub fn for_parse_failure(_failure: &crate::parser::ParseError) -> Self {
        Self::empty()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn for_test() -> Self {
        Self::empty()
    }

    /// Start a run from a Judge report, collecting its placement findings.
    pub fn new<B: BindingAddress>(report: &ExpressionReport<B>) -> Self {
        let mut run = Self::empty();
        run.include(report);
        run
    }
    pub fn include<B: BindingAddress>(&mut self, report: &ExpressionReport<B>) {
        self.include_in(report, FindingSubject::Root);
    }
    /// Collect produced placement findings even when an entry skips admission.
    pub fn include_file<X, D, B: BindingAddress>(
        &mut self,
        file: &crate::parser::File<
            X,
            crate::resource::ParserPlaceholder,
            crate::resource::ParserPlaceholder,
            D,
            B,
        >,
    ) {
        self.include(file.expression_report());
    }
    pub fn include_in<B: BindingAddress>(
        &mut self,
        report: &ExpressionReport<B>,
        subject: FindingSubject,
    ) {
        self.conversions
            .record_batch(report.placements.clone(), subject);
    }

    pub(crate) fn produced_placements(&mut self, batch: std::sync::Arc<crate::ConversionChannel>) {
        self.conversions.record_batch(batch, FindingSubject::Root);
    }

    /// Admit one resource use with the run's shared coverage. Only this driver
    /// records admitted use identities; presentation clients supply no visited set.
    pub fn admit_resource<X, D, B: BindingAddress>(
        &mut self,
        request: super::admission::attributes::ResourceAdmissionRequest<'_, '_, X, D, B>,
    ) -> super::admission::attributes::ResourceAdmissionOutcome<B>
    where
        D: crate::parser::DeferredForPhaseTraversal<
                crate::resource::ParserPlaceholder,
                crate::resource::ParserPlaceholder,
                B,
            >,
    {
        self.admit_configuration(request.report(), FindingSubject::Root);
        let resource = request.resource();
        let findings = self.walk_resource(resource, |coverage| {
            super::admission::attributes::resource_attribute_admissions(request, coverage)
        });
        self.record_admitted_resource(resource);
        findings
    }

    fn record_admitted_resource<D, B: BindingAddress>(
        &mut self,
        resource: &crate::parser::AnalysisResourceRef<
            '_,
            crate::resource::ParserPlaceholder,
            crate::resource::ParserPlaceholder,
            D,
            B,
        >,
    ) where
        D: crate::parser::DeferredForPhaseTraversal<
                crate::resource::ParserPlaceholder,
                crate::resource::ParserPlaceholder,
                B,
            >,
    {
        let (identity, revision) = admission_use(resource);
        self.admitted_uses
            .entry(identity)
            .and_modify(|previous| {
                *previous = match (*previous, revision) {
                    (Some(previous), Some(current)) => Some(previous.latest(current)),
                    (None, current) => current,
                    (previous @ Some(_), None) => previous,
                };
            })
            .or_insert(revision);
    }

    #[cfg(test)]
    pub(crate) fn work_for<B: BindingAddress>(&self, _report: &ExpressionReport<B>) -> usize {
        self.coverage.work()
    }
    pub(crate) fn walk_resource<'a, P, T, D, B, U>(
        &mut self,
        resource: &crate::parser::AnalysisResourceRef<'a, P, T, D, B>,
        walk: impl FnOnce(&mut crate::schema::value_validation::WalkCoverage) -> U,
    ) -> U
    where
        P: crate::resource::ValueKind,
        T: crate::resource::ValueKind,
        B: BindingAddress,
        D: crate::parser::DeferredForPhaseTraversal<P, T, B>,
    {
        let subject = resource
            .module_source()
            .and_then(crate::resource::ModuleSource::module_call)
            .map_or(FindingSubject::Root, |module| {
                FindingSubject::Module(
                    module
                        .module_call_path()
                        .calls()
                        .map(|call| format!("{} ({})", call.module_name, call.display_label()))
                        .collect::<Vec<_>>()
                        .join(" -> "),
                )
            });
        self.walk_in(subject, walk)
    }
    pub(crate) fn walk_in<T>(
        &mut self,
        subject: FindingSubject,
        walk: impl FnOnce(&mut crate::schema::value_validation::WalkCoverage) -> T,
    ) -> T {
        self.coverage.in_subject(subject, walk)
    }
    pub(super) fn ordinary(
        &mut self,
        findings: impl IntoIterator<Item = ResourceAdmissionFinding>,
        subject: FindingSubject,
    ) {
        self.ordinary.extend(findings.into_iter().map(|finding| {
            (
                subject.clone(),
                OrdinaryFinding::Resource(Box::new(finding)),
            )
        }));
    }
    pub fn complete(mut self) -> ResourceValidationReport<E> {
        self.conversions.extend(self.coverage.take_conversions());
        ResourceValidationReport {
            ordinary: self.ordinary,
            conversions: self.conversions,
            promises: self.promises,
        }
    }
}

/// Permission supplied by a full-validation owner to report boundary promises.
/// Recovery collectors have no such capability.
pub trait BoundaryPromiseCapability {}

/// Authored sink checks transfer their conversion channel to the run before
/// exposing their ordinary result. This is not a presentation exit.
pub struct SinkFindings<T> {
    pub(super) ordinary: T,
    pub(super) conversions: crate::ConversionChannel,
    pub(super) promises: Vec<crate::parser::Located<crate::parser::retained::FunctionTypePromise>>,
}
impl<T> SinkFindings<T> {
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn expect_ordinary_for_test(self) -> T {
        assert!(
            self.conversions.findings().is_empty(),
            "conversion fixture must use the production validation driver"
        );
        assert!(
            self.promises.is_empty(),
            "type-promise fixture must consume the production validation report: {:?}",
            self.promises
        );
        self.ordinary
    }

    pub(super) fn new(
        ordinary: T,
        conversions: crate::ConversionChannel,
        promises: Vec<crate::parser::Located<crate::parser::retained::FunctionTypePromise>>,
    ) -> Self {
        Self {
            ordinary,
            conversions,
            promises,
        }
    }
    pub(super) fn map<U>(self, map: impl FnOnce(T) -> U) -> SinkFindings<U> {
        SinkFindings {
            ordinary: map(self.ordinary),
            conversions: self.conversions,
            promises: self.promises,
        }
    }
    pub fn into_validation<E: ValidationClientError>(
        self,
        run: &mut ConversionValidation<E>,
        subject: FindingSubject,
    ) -> T {
        run.conversions.extend(self.conversions.in_subject(subject));
        self.ordinary
    }

    /// Full validation is the only sink exit that can report boundary promises.
    ///
    /// ```compile_fail,E0061
    /// use carina_core::validation::{ConversionValidation, FindingSubject, SinkFindings};
    /// fn without_permission(findings: SinkFindings<()>, run: &mut ConversionValidation) {
    ///     findings.into_full_validation(run, FindingSubject::Root);
    /// }
    /// ```
    pub fn into_full_validation<E: ValidationClientError>(
        self,
        run: &mut ConversionValidation<E>,
        subject: FindingSubject,
        _full: &impl BoundaryPromiseCapability,
    ) -> T {
        run.conversions.extend(self.conversions.in_subject(subject));
        run.include_function_promises(self.promises);
        self.ordinary
    }

    /// Editor clients retain their existing ordinary/conversion judgement and
    /// add only the promise from the shared boundary judgement.
    pub fn include_boundary_promises<E: ValidationClientError>(
        self,
        run: &mut ConversionValidation<E>,
        _full: &impl BoundaryPromiseCapability,
    ) {
        run.include_function_promises(self.promises);
    }
}
impl<T: std::fmt::Debug> std::fmt::Debug for SinkFindings<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SinkFindings")
            .field("ordinary", &self.ordinary)
            .field("conversions", &self.conversions)
            .field("promises", &self.promises)
            .finish()
    }
}
impl<E: ValidationClientError> ConversionValidation<E> {
    pub fn reject_sink(
        &mut self,
        rejection: crate::parser::retained::ConversionRejection,
        subject: FindingSubject,
    ) {
        self.conversions
            .extend(rejection.into_channel().in_subject(subject));
    }
}
