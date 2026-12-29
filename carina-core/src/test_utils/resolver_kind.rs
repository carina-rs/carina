//! Scoped observations of the production directory resolver. No raw enriched values escape.
//! Observed entries require `session = None` (asserted in the facade);
//! replay is never permitted to record checks through a live session.
use crate::{config_loader, parser::ProviderContext, paths::ResolvedPath, schema::SchemaRegistry};
use std::cell::RefCell;

pub const EVENTS: &[&str] = crate::parser::RESOLUTION_EVENTS;
pub const STORAGE_EVENTS: &[&str] = crate::parser::STORAGE_EVENTS;
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageCounts(pub [usize; STORAGE_EVENTS.len()]);
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts(pub [usize; EVENTS.len()]);
impl Counts {
    pub fn get(&self, name: &str) -> usize {
        self.0[EVENTS
            .iter()
            .position(|event| *event == name)
            .expect("event name")]
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvocationKind {
    PerFile,
    Merged,
}
#[derive(Clone, Debug)]
pub struct PathObservation {
    pub path: String,
    pub segmented: bool,
    pub conversion_depth: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputObservation {
    pub shape: &'static str,
    pub direct_path: Option<String>,
    pub coalesce_left_deferred: bool,
}
#[derive(Clone, Debug)]
pub struct RootObservation {
    pub invocation: usize,
    pub invocation_kind: InvocationKind,
    pub entry: &'static str,
    pub full: bool,
    pub matches_plain: bool,
    pub paths: Vec<PathObservation>,
    pub input: InputObservation,
    pub counts: Counts,
    pub oracle_counts: Counts,
}
#[derive(Clone, Debug)]
pub struct InvocationObservation {
    pub ordinal: usize,
    pub kind: InvocationKind,
    pub entry: &'static str,
    pub counts: Counts,
    pub oracle_counts: Counts,
    pub storage_counts: StorageCounts,
    pub oracle_storage_counts: StorageCounts,
    pub same_inputs: bool,
    pub same_roots: bool,
    pub same_error: bool,
}
/// Publication identity contains no values or parse IDs. The ordinal preserves
/// multiplicity and source order within each invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootPublication {
    pub invocation: usize,
    pub kind: InvocationKind,
    pub entry: &'static str,
    pub ordinal: usize,
    pub full: bool,
    pub input: InputObservation,
}
fn publications(roots: &[RootObservation]) -> Vec<RootPublication> {
    let mut ordinals = std::collections::BTreeMap::<usize, usize>::new();
    roots
        .iter()
        .map(|root| {
            let ordinal = ordinals.entry(root.invocation).or_default();
            *ordinal += 1;
            RootPublication {
                invocation: root.invocation,
                kind: root.invocation_kind,
                entry: root.entry,
                ordinal: *ordinal,
                full: root.full,
                input: root.input.clone(),
            }
        })
        .collect()
}
#[derive(Default, Debug)]
pub struct ProjectionReport {
    pub roots: Vec<RootObservation>,
    pub invocations: Vec<InvocationObservation>,
    pub plain_strict_succeeded: bool,
    pub plain_diagnostics_succeeded: bool,
    pub plain_publications: Vec<RootPublication>,
    pub strict_succeeded: bool,
    pub diagnostics_succeeded: bool,
    pub strict_error_matches: bool,
    pub diagnostics_error_matches: bool,
}
impl ProjectionReport {
    pub fn publications(&self) -> Vec<RootPublication> {
        publications(&self.roots)
    }
}
#[derive(Default)]
struct State {
    active: bool,
    plain_capture: bool,
    oracle: bool,
    per_file: bool,
    entry: &'static str,
    ordinal: usize,
    invocation: Option<Frame>,
    roots: Vec<RootObservation>,
    invocations: Vec<InvocationObservation>,
}
struct Frame {
    ordinal: usize,
    kind: InvocationKind,
    entry: &'static str,
    counts: Counts,
    oracle_counts: Counts,
    root_counts: Counts,
    root_oracle_counts: Counts,
    storage_counts: StorageCounts,
    oracle_storage_counts: StorageCounts,
    same_inputs: bool,
    same_roots: bool,
    same_error: bool,
}
thread_local! {static OBSERVER:RefCell<State>=RefCell::new(State::default());}
struct ObserverGuard(State);
impl ObserverGuard {
    fn install(plain_capture: bool) -> Self {
        Self(OBSERVER.with(|s| {
            s.replace(State {
                active: true,
                plain_capture,
                ..State::default()
            })
        }))
    }
}
impl Drop for ObserverGuard {
    fn drop(&mut self) {
        OBSERVER.with(|s| {
            s.replace(std::mem::take(&mut self.0));
        });
    }
}
pub(crate) fn is_observing() -> bool {
    OBSERVER.with(|s| {
        let s = s.borrow();
        s.active && !s.oracle
    })
}
pub(crate) fn is_plain_capture() -> bool {
    OBSERVER.with(|state| state.borrow().plain_capture)
}
pub(crate) fn count(event: usize) {
    OBSERVER.with(|s| {
        let mut s = s.borrow_mut();
        if !s.active {
            return;
        }
        let oracle = s.oracle;
        if let Some(frame) = &mut s.invocation {
            if event >= EVENTS.len() {
                let counts = if oracle {
                    &mut frame.oracle_storage_counts
                } else {
                    &mut frame.storage_counts
                };
                counts.0[event - EVENTS.len()] += 1;
            } else if oracle {
                frame.oracle_counts.0[event] += 1;
                frame.root_oracle_counts.0[event] += 1;
            } else {
                frame.counts.0[event] += 1;
                frame.root_counts.0[event] += 1;
            }
        }
    });
}
pub(crate) struct PerFileGuard(bool);
impl PerFileGuard {
    pub(crate) fn enter() -> Self {
        Self(OBSERVER.with(|s| {
            let mut s = s.borrow_mut();
            let old = s.per_file;
            s.per_file = true;
            old
        }))
    }
}
impl Drop for PerFileGuard {
    fn drop(&mut self) {
        OBSERVER.with(|s| s.borrow_mut().per_file = self.0);
    }
}
pub(crate) struct InvocationGuard(Option<Frame>);
impl InvocationGuard {
    pub(crate) fn enter(merged: bool) -> Self {
        OBSERVER.with(|s| {
            let mut s = s.borrow_mut();
            s.ordinal += 1;
            let ordinal = s.ordinal;
            let entry = s.entry;
            let merged = merged && !s.per_file;
            let previous = s.invocation.replace(Frame {
                ordinal,
                entry,
                kind: if merged {
                    InvocationKind::Merged
                } else {
                    InvocationKind::PerFile
                },
                counts: Counts::default(),
                oracle_counts: Counts::default(),
                root_counts: Counts::default(),
                root_oracle_counts: Counts::default(),
                storage_counts: StorageCounts::default(),
                oracle_storage_counts: StorageCounts::default(),
                same_inputs: false,
                same_roots: false,
                same_error: false,
            });
            Self(previous)
        })
    }
}
impl Drop for InvocationGuard {
    fn drop(&mut self) {
        OBSERVER.with(|s| {
            let mut s = s.borrow_mut();
            let frame = s.invocation.take().expect("root invocation");
            s.invocations.push(InvocationObservation {
                ordinal: frame.ordinal,
                kind: frame.kind,
                entry: frame.entry,
                counts: frame.counts,
                oracle_counts: frame.oracle_counts,
                storage_counts: frame.storage_counts,
                oracle_storage_counts: frame.oracle_storage_counts,
                same_inputs: frame.same_inputs,
                same_roots: frame.same_roots,
                same_error: frame.same_error,
            });
            s.invocation = self.0.take();
        });
    }
}
pub(crate) struct OracleGuard(bool);
impl OracleGuard {
    pub(crate) fn enter() -> Self {
        Self(OBSERVER.with(|s| {
            let mut s = s.borrow_mut();
            let old = s.oracle;
            s.oracle = true;
            old
        }))
    }
}
impl Drop for OracleGuard {
    fn drop(&mut self) {
        OBSERVER.with(|s| s.borrow_mut().oracle = self.0);
    }
}
pub(crate) fn publish(
    matches_plain: bool,
    full: bool,
    paths: Vec<PathObservation>,
    input: InputObservation,
) {
    OBSERVER.with(|s| {
        let mut s = s.borrow_mut();
        let frame = s.invocation.as_mut().expect("root invocation");
        let invocation = frame.ordinal;
        let invocation_kind = frame.kind;
        let entry = frame.entry;
        let counts = std::mem::take(&mut frame.root_counts);
        let oracle_counts = std::mem::take(&mut frame.root_oracle_counts);
        s.roots.push(RootObservation {
            invocation,
            invocation_kind,
            entry,
            full,
            matches_plain,
            paths,
            input,
            counts,
            oracle_counts,
        });
    });
}
/// Compare safe, typed diagnostic identity and presentation without Debug-formatting values.
pub(crate) fn same_parse_error(
    a: &crate::parser::ParseError,
    b: &crate::parser::ParseError,
) -> bool {
    use crate::parser::{ParseErrorLayer, ParseErrorLeaf};
    use std::error::Error;
    fn chain(error: &dyn Error) -> Vec<String> {
        let mut items = Vec::new();
        let mut next = Some(error);
        while let Some(error) = next {
            items.push(error.to_string());
            next = error.source();
        }
        items
    }
    if std::mem::discriminant(a) != std::mem::discriminant(b)
        || a.diagnostic_range() != b.diagnostic_range()
        || a.source_file() != b.source_file()
        || a.secret_position_report().map(|report| report.findings())
            != b.secret_position_report().map(|report| report.findings())
        || a.diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)
            != b.diagnostics(None, crate::parser::ParseDiagnosticStyle::Machine)
        || chain(a) != chain(b)
    {
        return false;
    }
    let leaf = match a.layer() {
        ParseErrorLayer::Located { path, inner } => {
            let ParseErrorLayer::Located {
                path: other_path,
                inner: other,
            } = b.layer()
            else {
                return false;
            };
            return path == other_path && same_parse_error(inner, other);
        }
        ParseErrorLayer::AtElement { finding, inner } => {
            let ParseErrorLayer::AtElement {
                finding: other_finding,
                inner: other,
            } = b.layer()
            else {
                return false;
            };
            return finding.location() == other_finding.location()
                && same_parse_error(inner, other);
        }
        ParseErrorLayer::DeferredForBodyTemplate {
            line,
            header,
            span,
            inner,
        } => {
            let ParseErrorLayer::DeferredForBodyTemplate {
                line: other_line,
                header: other_header,
                span: other_span,
                inner: other,
            } = b.layer()
            else {
                return false;
            };
            return (line, header, span) == (other_line, other_header, other_span)
                && same_parse_error(inner, other);
        }
        ParseErrorLayer::Leaf(leaf) => leaf,
    };
    let ParseErrorLayer::Leaf(other) = b.layer() else {
        return false;
    };
    if std::mem::discriminant(leaf) != std::mem::discriminant(other) {
        return false;
    }
    match leaf {
        ParseErrorLeaf::ValueKeyedSubscript { span } => {
            if let ParseErrorLeaf::ValueKeyedSubscript { span: other_span } = other {
                span == other_span
            } else {
                false
            }
        }
        ParseErrorLeaf::ForIterableShape { error, span } => {
            if let ParseErrorLeaf::ForIterableShape {
                error: other_error,
                span: other_span,
            } = other
            {
                error == other_error && span == other_span
            } else {
                false
            }
        }
        ParseErrorLeaf::Evaluation { line, error } => {
            if let ParseErrorLeaf::Evaluation {
                line: other_line,
                error: other_error,
            } = other
            {
                line == other_line && error == other_error
            } else {
                false
            }
        }
        ParseErrorLeaf::KeywordAsName { keyword, span } => {
            if let ParseErrorLeaf::KeywordAsName {
                keyword: other_keyword,
                span: other_span,
            } = other
            {
                keyword == other_keyword && span == other_span
            } else {
                false
            }
        }
        ParseErrorLeaf::RequireOutsideArguments { span } => {
            if let ParseErrorLeaf::RequireOutsideArguments { span: other_span } = other {
                span == other_span
            } else {
                false
            }
        }
        ParseErrorLeaf::InterpolationInConstraintString {
            kind,
            line,
            column,
            span,
        } => {
            if let ParseErrorLeaf::InterpolationInConstraintString {
                kind: other_kind,
                line: other_line,
                column: other_column,
                span: other_span,
            } = other
            {
                kind == other_kind
                    && line == other_line
                    && column == other_column
                    && span == other_span
            } else {
                false
            }
        }
        ParseErrorLeaf::UnboundLoopRead { kind, line, span } => {
            if let ParseErrorLeaf::UnboundLoopRead {
                kind: other_kind,
                line: other_line,
                span: other_span,
            } = other
            {
                kind == other_kind && line == other_line && span == other_span
            } else {
                false
            }
        }
        ParseErrorLeaf::UnresolvedDeclarationType {
            token,
            line,
            message,
        } => {
            if let ParseErrorLeaf::UnresolvedDeclarationType {
                token: other_token,
                line: other_line,
                message: other_message,
            } = other
            {
                token == other_token && line == other_line && message == other_message
            } else {
                false
            }
        }
        ParseErrorLeaf::SecretDerivedBackendAttribute {
            backend_type,
            attribute,
            line,
            start_column,
            end_column,
        } => {
            if let ParseErrorLeaf::SecretDerivedBackendAttribute {
                backend_type: other_backend_type,
                attribute: other_attribute,
                line: other_line,
                start_column: other_start_column,
                end_column: other_end_column,
            } = other
            {
                backend_type == other_backend_type
                    && attribute == other_attribute
                    && line == other_line
                    && start_column == other_start_column
                    && end_column == other_end_column
            } else {
                false
            }
        }
        ParseErrorLeaf::UndefinedIdentifier {
            name,
            line,
            span,
            suggestion,
            in_scope,
        } => {
            if let ParseErrorLeaf::UndefinedIdentifier {
                name: other_name,
                line: other_line,
                span: other_span,
                suggestion: other_suggestion,
                in_scope: other_in_scope,
            } = other
            {
                name == other_name
                    && line == other_line
                    && span == other_span
                    && suggestion == other_suggestion
                    && in_scope == other_in_scope
            } else {
                false
            }
        }
        ParseErrorLeaf::UndefinedDeferredIterable {
            name,
            line,
            span,
            suggestion,
            in_scope,
        } => {
            if let ParseErrorLeaf::UndefinedDeferredIterable {
                name: other_name,
                line: other_line,
                span: other_span,
                suggestion: other_suggestion,
                in_scope: other_in_scope,
            } = other
            {
                name == other_name
                    && line == other_line
                    && span == other_span
                    && suggestion == other_suggestion
                    && in_scope == other_in_scope
            } else {
                false
            }
        }
        ParseErrorLeaf::CyclicLetBinding { chain } => {
            if let ParseErrorLeaf::CyclicLetBinding { chain: other_chain } = other {
                chain == other_chain
            } else {
                false
            }
        }
        ParseErrorLeaf::ForKey(value) => {
            if let ParseErrorLeaf::ForKey(other_value) = other {
                value == other_value
            } else {
                false
            }
        }
        ParseErrorLeaf::UnavailableSecret(value) => {
            if let ParseErrorLeaf::UnavailableSecret(other_value) = other {
                value == other_value
            } else {
                false
            }
        }
        ParseErrorLeaf::Syntax(value) => {
            if let ParseErrorLeaf::Syntax(other_value) = other {
                std::ops::Deref::deref(value) == std::ops::Deref::deref(other_value)
            } else {
                false
            }
        }
        ParseErrorLeaf::DeferredForBodyUnsupported(value) => {
            if let ParseErrorLeaf::DeferredForBodyUnsupported(other_value) = other {
                value == other_value
            } else {
                false
            }
        }
        // Presentation and typed identity above already compare these leaves.
        ParseErrorLeaf::ProviderSecret(_)
        | ParseErrorLeaf::RetainedEvidence(_)
        | ParseErrorLeaf::ProviderFunction { .. }
        | ParseErrorLeaf::InsideSecret { .. }
        | ParseErrorLeaf::SecretInConstraint { .. }
        | ParseErrorLeaf::ValueWalk(_)
        | ParseErrorLeaf::ProtectedFile(_)
        | ParseErrorLeaf::InvalidExpression { .. }
        | ParseErrorLeaf::InvalidAuthoredExpression { .. }
        | ParseErrorLeaf::InvalidFloatLiteral { .. }
        | ParseErrorLeaf::IntegerArithmetic { .. }
        | ParseErrorLeaf::UnknownFunction { .. }
        | ParseErrorLeaf::ReservedResourceAttribute { .. }
        | ParseErrorLeaf::InterpolationNotAllowedInLiteralString { .. }
        | ParseErrorLeaf::InvalidResourceIdentity { .. }
        | ParseErrorLeaf::BackendValueNotKnown(_)
        | ParseErrorLeaf::InvalidResourceType(_)
        | ParseErrorLeaf::DuplicateBinding { .. }
        | ParseErrorLeaf::InternalError { .. }
        | ParseErrorLeaf::RecursiveFunction(_)
        | ParseErrorLeaf::UserFunctionError(_) => true,
    }
}

pub(crate) fn take_oracle_root_counts() -> Counts {
    OBSERVER.with(|s| {
        std::mem::take(
            &mut s
                .borrow_mut()
                .invocation
                .as_mut()
                .expect("invocation")
                .root_oracle_counts,
        )
    })
}
pub(crate) fn set_oracle_root_counts(counts: Counts) {
    OBSERVER.with(|s| {
        s.borrow_mut()
            .invocation
            .as_mut()
            .expect("invocation")
            .root_oracle_counts = counts
    });
}
pub(crate) fn finish_invocation(same_inputs: bool, same_roots: bool, same_error: bool) {
    OBSERVER.with(|s| {
        let mut s = s.borrow_mut();
        let frame = s.invocation.as_mut().expect("invocation");
        frame.same_inputs = same_inputs;
        frame.same_roots = same_roots;
        frame.same_error = same_error;
    });
}
fn same_configuration_failure(
    a: Option<&config_loader::ConfigurationLoadFailure>,
    b: Option<&config_loader::ConfigurationLoadFailure>,
) -> bool {
    use config_loader::ConfigurationLoadDiagnostic;
    match a {
        None => b.is_none(),
        Some(a) => {
            let Some(b) = b else {
                return false;
            };
            a.kind() == b.kind()
                && a.to_string() == b.to_string()
                && a.diagnostics().len() == b.diagnostics().len()
                && a.diagnostics()
                    .iter()
                    .zip(b.diagnostics())
                    .all(|(a, b)| match a {
                        ConfigurationLoadDiagnostic::Parse { file, error } => {
                            if let ConfigurationLoadDiagnostic::Parse {
                                file: other_file,
                                error: other_error,
                            } = b
                            {
                                file == other_file && same_parse_error(error, other_error)
                            } else {
                                false
                            }
                        }
                        ConfigurationLoadDiagnostic::Message { file, message } => {
                            if let ConfigurationLoadDiagnostic::Message {
                                file: other_file,
                                message: other_message,
                            } = b
                            {
                                file == other_file && message == other_message
                            } else {
                                false
                            }
                        }
                    })
        }
    }
}
fn same_directory_failure(
    a: Option<&config_loader::DirectoryParseFailure>,
    b: Option<&config_loader::DirectoryParseFailure>,
) -> bool {
    match a {
        None => b.is_none(),
        Some(a) => {
            let Some(b) = b else {
                return false;
            };
            a.to_string() == b.to_string()
                && a.source_file() == b.source_file()
                && match a.parse_error() {
                    None => b.parse_error().is_none(),
                    Some(error) => b
                        .parse_error()
                        .is_some_and(|other| same_parse_error(error, other)),
                }
                && a.element_diagnostic().map(|error| error.location())
                    == b.element_diagnostic().map(|error| error.location())
                && a.io_error()
                    .map(|error| (error.kind(), error.raw_os_error()))
                    == b.io_error()
                        .map(|error| (error.kind(), error.raw_os_error()))
        }
    }
}
/// Every invocation replays the original saved input, including failures and
/// shared plain backend/directive work. These entries use None sessions only.
/// Nested module fixture directories are loaded as roots, not expanded as modules.
pub fn compare_directory(
    path: &ResolvedPath,
    config: &ProviderContext,
    schemas: &SchemaRegistry,
) -> ProjectionReport {
    // A separate plain production run uses only an identity publication
    // collector: no enriched lowering, saved-input replay or value comparisons.
    let (plain_strict, plain_diagnostics, plain_publications) = {
        let _plain = ObserverGuard::install(true);
        OBSERVER.with(|s| s.borrow_mut().entry = "strict");
        let strict = config_loader::load_configuration_report(path, config, schemas).err();
        OBSERVER.with(|s| s.borrow_mut().entry = "diagnostics");
        let diagnostics =
            config_loader::parse_directory_with_overrides_and_diagnostics_with_schemas(
                path,
                config,
                &config_loader::SourceOverrides::new(),
                schemas,
            )
            .err();
        let roots = OBSERVER.with(|s| publications(&s.borrow().roots));
        (strict, diagnostics, roots)
    };
    let _guard = ObserverGuard::install(false);
    OBSERVER.with(|s| s.borrow_mut().entry = "strict");
    let strict_error = config_loader::load_configuration_report(path, config, schemas).err();
    OBSERVER.with(|s| s.borrow_mut().entry = "diagnostics");
    let diagnostics_error =
        config_loader::parse_directory_with_overrides_and_diagnostics_with_schemas(
            path,
            config,
            &config_loader::SourceOverrides::new(),
            schemas,
        )
        .err();
    let (roots, invocations) = OBSERVER.with(|s| {
        let mut s = s.borrow_mut();
        (
            std::mem::take(&mut s.roots),
            std::mem::take(&mut s.invocations),
        )
    });
    ProjectionReport {
        roots,
        invocations,
        plain_strict_succeeded: plain_strict.is_none(),
        plain_diagnostics_succeeded: plain_diagnostics.is_none(),
        plain_publications,
        strict_succeeded: strict_error.is_none(),
        diagnostics_succeeded: diagnostics_error.is_none(),
        strict_error_matches: same_configuration_failure(
            plain_strict.as_ref(),
            strict_error.as_ref(),
        ),
        diagnostics_error_matches: same_directory_failure(
            plain_diagnostics.as_ref(),
            diagnostics_error.as_ref(),
        ),
    }
}
