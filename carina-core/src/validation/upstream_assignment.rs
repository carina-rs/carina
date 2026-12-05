//! Consumer assignment policy for every upstream-export read.

use crate::parser::TypeExpr;
use crate::resource::{PathSegment, Subscript};
use crate::schema::{AssignmentSink, AttrTypeKind, Compiled, MismatchTypeNames, TypeAssignability};
use crate::static_type::{
    UpstreamExportDescription, UpstreamExportRead, UpstreamExportShape, UpstreamUncheckedReason,
    UpstreamValueOrigin,
};
use crate::upstream_exports::UpstreamExportType;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UpstreamAssignmentSource {
    export_type: UpstreamExportType,
    binding: String,
    export: String,
    segments: Vec<UpstreamSelection>,
    use_path: UpstreamUsePath,
    flow: Vec<UpstreamValueStep>,
}

#[derive(Debug, Clone, PartialEq)]
enum UpstreamUsePath {
    Export,
    Binding(String),
    Unspellable,
}

/// Non-empty upstream evidence shared by expression and reference judgements.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UpstreamSources {
    first: Box<UpstreamAssignmentSource>,
    rest: Vec<UpstreamAssignmentSource>,
}
impl UpstreamSources {
    pub(crate) fn one(first: UpstreamAssignmentSource) -> Self {
        Self {
            first: Box::new(first),
            rest: Vec::new(),
        }
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = &UpstreamAssignmentSource> {
        std::iter::once(self.first.as_ref()).chain(&self.rest)
    }
    fn map(&self, f: impl Fn(&UpstreamAssignmentSource) -> UpstreamAssignmentSource) -> Self {
        Self {
            first: Box::new(f(&self.first)),
            rest: self.rest.iter().map(f).collect(),
        }
    }
    pub(crate) fn selected(&self, steps: &[PathSegment]) -> Self {
        self.map(|source: &UpstreamAssignmentSource| {
            let mut source = source.clone();
            source.extend(steps);
            source
        })
    }
    pub(crate) fn first(&self) -> &UpstreamAssignmentSource {
        &self.first
    }
}
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UpstreamComputation {
    List,
    Map(Vec<String>),
    Interpolation,
    Builtin(Option<crate::builtins::Builtin>),
    BuiltinResult(Option<crate::builtins::Builtin>),
    Opaque,
    Integer,
    Selected(Vec<PathSegment>),
    Element,
}
/// Source evidence shared by sealed expression and reference judgements.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UpstreamProvenance {
    Local,
    Upstream(UpstreamSources),
}
#[derive(Debug, Clone, PartialEq)]
struct UpstreamValueStep {
    operation: UpstreamComputation,
    input: usize,
    result: Option<TypeExpr>,
}
impl UpstreamProvenance {
    pub(crate) fn export(source: UpstreamAssignmentSource) -> Self {
        Self::Upstream(UpstreamSources::one(source))
    }
    pub(crate) fn sources(&self) -> impl Iterator<Item = &UpstreamAssignmentSource> {
        match self {
            Self::Local => None,
            Self::Upstream(sources) => Some(sources),
        }
        .into_iter()
        .flat_map(UpstreamSources::iter)
    }
    pub(crate) fn computed<'a>(
        inputs: impl IntoIterator<Item = &'a Self>,
        result: Option<TypeExpr>,
        operation: UpstreamComputation,
    ) -> Self {
        let derived = inputs
            .into_iter()
            .enumerate()
            .map(|(input, origin)| {
                origin.map(&|source| {
                    let mut source = source.clone();
                    source.flow.push(UpstreamValueStep {
                        operation: operation.clone(),
                        input,
                        result: result.clone(),
                    });
                    source
                })
            })
            .collect::<Vec<_>>();
        Self::merged(derived.iter())
    }
    pub(crate) fn converted(_operand: &Self) -> Self {
        Self::Local
    }
    pub(crate) fn declared<'a>(inputs: impl IntoIterator<Item = &'a Self>) -> Self {
        let _inputs = inputs.into_iter().collect::<Vec<_>>();
        Self::Local
    }
    fn map(&self, f: &dyn Fn(&UpstreamAssignmentSource) -> UpstreamAssignmentSource) -> Self {
        match self {
            Self::Local => Self::Local,
            Self::Upstream(sources) => Self::Upstream(sources.map(f)),
        }
    }
    pub(crate) fn selected(&self, steps: &[PathSegment]) -> Self {
        self.map(&|source| {
            let mut source = source.clone();
            source.extend(steps);
            source
        })
    }
    pub(crate) fn returned(&self) -> Self {
        self.map(&|source| {
            let mut source = source.clone();
            source.use_path = UpstreamUsePath::Unspellable;
            source
        })
    }
    pub(crate) fn element(&self) -> Self {
        self.map(&UpstreamAssignmentSource::iterable_element)
    }
    pub(crate) fn map_element(&self) -> Self {
        self.map(&UpstreamAssignmentSource::iterable_map_element)
    }

    pub(crate) fn at_use(&self, path: String) -> Self {
        self.map(&|source| {
            let mut source = source.clone();
            source.use_path = UpstreamUsePath::Binding(path.clone());
            source
        })
    }
    pub(crate) fn merged<'a>(sources: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut all = Vec::new();
        for source in sources.into_iter().flat_map(Self::sources) {
            if !all.contains(source) {
                all.push(source.clone());
            }
        }
        let mut all = all.into_iter();
        match all.next() {
            Some(first) => Self::Upstream(UpstreamSources {
                first: Box::new(first),
                rest: all.collect(),
            }),
            None => Self::Local,
        }
    }
    fn all_checks(
        &self,
        mut check: impl FnMut(&UpstreamAssignmentSource) -> UpstreamAssignmentCheck,
    ) -> UpstreamAssignmentCheck {
        let mut result = UpstreamAssignmentCheck::TypeChecked;
        for source in self.sources() {
            match check(source) {
                UpstreamAssignmentCheck::TypeChecked => {}
                invalid @ UpstreamAssignmentCheck::ReferenceInvalid(_) => result = invalid,
                UpstreamAssignmentCheck::Deferred => result = UpstreamAssignmentCheck::Deferred,
                rejected @ UpstreamAssignmentCheck::Rejected(_) => return rejected,
            }
        }
        result
    }
    pub(crate) fn check(
        &self,
        sink: AssignmentSink<'_, Compiled>,
        site: UpstreamAssignmentSite<'_>,
    ) -> UpstreamAssignmentCheck {
        self.all_checks(|source| source.check(sink, site))
    }
    pub(crate) fn check_shape(&self, shape: UpstreamShapeRequirement) -> UpstreamAssignmentCheck {
        self.all_checks(|source| source.check_shape(shape))
    }
    pub(crate) fn unavailable_sink(&self, expected: String) -> UpstreamAssignmentCheck {
        self.all_checks(|source| source.unavailable_sink(expected.clone()))
    }
}

#[derive(Debug, Clone, PartialEq)]
enum UpstreamSelection {
    Access(PathSegment),
    Element,
    MapElement,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UpstreamAssignmentFinding {
    AtResourceAttribute {
        attribute: String,
        finding: Box<Self>,
    },
    AtFunction {
        context: String,
        finding: Box<Self>,
    },
    Mismatch {
        source: String,
        types: MismatchTypeNames,
    },
    AnnotationRequired {
        source: String,
        expected: String,
        reason: AnnotationReason,
        advice: Box<UpstreamAssignmentAdvice>,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamFindingKind {
    Mismatch,
    AnnotationRequired,
}
impl UpstreamAssignmentFinding {
    pub fn kind(&self) -> UpstreamFindingKind {
        match self {
            Self::Mismatch { .. } => UpstreamFindingKind::Mismatch,
            Self::AnnotationRequired { .. } => UpstreamFindingKind::AnnotationRequired,
            Self::AtFunction { finding, .. } | Self::AtResourceAttribute { finding, .. } => {
                finding.kind()
            }
        }
    }
    pub(crate) fn at_resource_attribute(self, attribute: String) -> Self {
        match self {
            already @ Self::AtResourceAttribute { .. } => already,
            Self::Mismatch { .. } | Self::AnnotationRequired { .. } | Self::AtFunction { .. } => {
                Self::AtResourceAttribute {
                    attribute,
                    finding: Box::new(self),
                }
            }
        }
    }
    pub(crate) fn at_function(self, context: String) -> Self {
        match self {
            already @ Self::AtFunction { .. } => already,
            Self::Mismatch { .. }
            | Self::AnnotationRequired { .. }
            | Self::AtResourceAttribute { .. } => Self::AtFunction {
                context,
                finding: Box::new(self),
            },
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AnnotationReason {
    InferredString,
    NonInferableBinding,
    SchemaUnavailable {
        provider: Option<String>,
        binding: String,
        attribute: bool,
    },
    CustomTypeSchemaUnavailable {
        provider: Option<String>,
        identity: String,
    },
    UnnameableInConsumer {
        provider: Option<String>,
        type_name: String,
        attribute: bool,
    },
    InferenceNotRun,
    ValueDependent,
    InferenceFailed,
    MissingValue,
    NoProjection,
    ProhibitedSecret,
    InvalidProjection,
    UnrepresentableType,
    SinkUnavailable,
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UpstreamAssignmentAdvice {
    Omitted(AdviceOmission),
    AnnotateEnumExport {
        export: String,
        identity: crate::schema::TypeIdentity,
        variant: String,
    },
    AnnotateLengthableExport {
        export: String,
        reexport: bool,
    },
    AnnotateValueExport {
        export: String,
        reexport: bool,
    },
    AnnotateScalarExport {
        export: String,
        reexport: bool,
    },
    AnnotateExport {
        export: String,
        annotation: String,
    },
    AnnotateReexport {
        export: String,
        annotation: String,
    },
    ConvertAtUse {
        attribute: String,
        source: String,
        target: String,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AdviceOmission {
    IncompatibleCoreType,
    ExportShapeConflict,
    PartialProjection,
    UnknownElementType,
    UnavailableType,
}

/// The DSL position at which a value is assigned.
///
/// Returned by [`super::admission::kind::Assignment::upstream_assignment_site`]
/// to describe the syntax and conversion targets supported by that boundary.
/// Resource and data-source attributes support named scalar conversions;
/// other declaration boundaries require a compatible exported type.
#[derive(Debug, Clone, Copy)]
pub enum UpstreamAssignmentSite<'a> {
    /// A typed declaration, function parameter, or module argument.
    Boundary,
    /// An operand of a scalar String interpolation.
    Interpolation,
    /// A resource or data-source attribute, identified by its authored name.
    ResourceAttribute(&'a str),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UpstreamProjectionError {
    Export { source: String, root: TypeExpr },
    Expression(crate::static_type::InferenceError),
}
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum UpstreamAssignmentCheck {
    ReferenceInvalid(UpstreamProjectionError),
    TypeChecked,
    Deferred,
    Rejected(UpstreamAssignmentFinding),
}
impl UpstreamAssignmentCheck {
    fn from_result(result: Result<(), UpstreamAssignmentFinding>) -> Self {
        match result {
            Ok(()) => Self::TypeChecked,
            Err(finding) => Self::Rejected(finding),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpstreamShapeRequirement {
    Any,
    List,
    Map,
    Collection,
    Lengthable,
}
impl UpstreamShapeRequirement {
    fn name(self) -> &'static str {
        match self {
            Self::Any => "a value",
            Self::List => "list",
            Self::Map => "map",
            Self::Collection => "list or map",
            Self::Lengthable => "list, map, or String",
        }
    }
    fn accepts(self, ty: &TypeExpr) -> bool {
        if self == Self::Any {
            return true;
        }
        match ty {
            TypeExpr::List(_) => matches!(self, Self::List | Self::Collection | Self::Lengthable),
            TypeExpr::Map(_) | TypeExpr::Struct { .. } => {
                matches!(self, Self::Map | Self::Collection | Self::Lengthable)
            }
            TypeExpr::String | TypeExpr::StringLiteral(_) => self == Self::Lengthable,
            TypeExpr::Simple(_) | TypeExpr::SchemaType { .. } => {
                self == Self::Lengthable
                    && super::lift_type_expr(ty).is_some_and(|ty| {
                        crate::schema::scalar_kind_for_schema_base(&ty)
                            == Some(crate::schema::RefinedScalarKind::String)
                    })
            }
            TypeExpr::Union(members) => members.iter().all(|member| self.accepts(member)),
            TypeExpr::Int
            | TypeExpr::Float
            | TypeExpr::Bool
            | TypeExpr::Duration
            | TypeExpr::UnloadedSchemaType(_)
            | TypeExpr::Ref(_)
            | TypeExpr::DottedUnresolved(_) => false,
        }
    }
}
enum UpstreamAssignmentTarget<'a> {
    Value(AssignmentSink<'a, Compiled>),
    Shape(UpstreamShapeRequirement),
    Unavailable(&'a str),
}

impl std::fmt::Display for UpstreamAssignmentFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::provider_text::DiagnosticText;
        match self {
            Self::AtResourceAttribute { attribute, finding } => match finding.as_ref() {
                Self::Mismatch { types, source } => write!(
                    f,
                    "cannot assign {} to '{}': {types} (from {})",
                    DiagnosticText::new(types.actual()),
                    DiagnosticText::new(attribute),
                    DiagnosticText::new(source)
                ),
                Self::AnnotationRequired { .. }
                | Self::AtFunction { .. }
                | Self::AtResourceAttribute { .. } => write!(
                    f,
                    "attribute '{}': {finding}",
                    DiagnosticText::new(attribute)
                ),
            },
            Self::AtFunction { context, finding } => {
                write!(f, "{}: ", DiagnosticText::new(context))?;
                match finding.as_ref() {
                    Self::Mismatch { types, .. } => types.fmt(f),
                    Self::AnnotationRequired { .. }
                    | Self::AtFunction { .. }
                    | Self::AtResourceAttribute { .. } => finding.fmt(f),
                }
            }
            Self::Mismatch { source, types } => write!(
                f,
                "Type mismatch: {types} (from {})",
                DiagnosticText::new(source)
            ),
            Self::AnnotationRequired {
                source,
                expected,
                reason,
                advice,
            } => {
                let source = DiagnosticText::new(source);
                let expected = DiagnosticText::new(expected);
                if matches!(reason, AnnotationReason::InferredString) {
                    write!(
                        f,
                        "upstream_state `{source}` has inferred type String, expected {expected}"
                    )?;
                } else {
                    write!(
                        f,
                        "upstream_state `{source}` cannot be checked against {expected}: "
                    )?;
                    match reason {
                        AnnotationReason::InferredString => unreachable!("rendered above"),
                        AnnotationReason::NonInferableBinding => {
                            f.write_str("the export re-exports another upstream_state")?
                        }
                        AnnotationReason::SchemaUnavailable {
                            provider: Some(provider),
                            attribute: true,
                            ..
                        } => write!(
                            f,
                            "the export's value is an attribute of provider `{}`, which this configuration does not declare",
                            DiagnosticText::new(provider)
                        )?,
                        AnnotationReason::SchemaUnavailable {
                            provider: Some(provider),
                            attribute: false,
                            ..
                        } => write!(
                            f,
                            "the export depends on an attribute of provider `{}`, which this configuration does not declare",
                            DiagnosticText::new(provider)
                        )?,
                        AnnotationReason::SchemaUnavailable {
                            provider: None,
                            binding,
                            attribute: _,
                        } => write!(
                            f,
                            "the provider schema for binding `{}` is unavailable",
                            DiagnosticText::new(binding)
                        )?,
                        AnnotationReason::CustomTypeSchemaUnavailable {
                            provider: Some(provider),
                            ..
                        } => write!(
                            f,
                            "the export's type requires provider `{}`, which this configuration does not declare",
                            DiagnosticText::new(provider)
                        )?,
                        AnnotationReason::CustomTypeSchemaUnavailable {
                            provider: None,
                            identity,
                        } => write!(
                            f,
                            "the schema for export type `{}` is unavailable",
                            DiagnosticText::new(identity)
                        )?,
                        AnnotationReason::UnnameableInConsumer {
                            provider: Some(provider),
                            attribute: true,
                            ..
                        } => write!(
                            f,
                            "the export's value is an attribute of provider `{}`, which this configuration does not declare",
                            DiagnosticText::new(provider)
                        )?,
                        AnnotationReason::UnnameableInConsumer {
                            provider: Some(provider),
                            attribute: false,
                            type_name,
                        } => write!(
                            f,
                            "export type `{}` requires provider `{}`, which this configuration does not declare",
                            DiagnosticText::new(type_name),
                            DiagnosticText::new(provider)
                        )?,
                        AnnotationReason::UnnameableInConsumer {
                            provider: None,
                            type_name,
                            ..
                        } => write!(
                            f,
                            "export type `{}` is not nameable in this configuration",
                            DiagnosticText::new(type_name)
                        )?,
                        AnnotationReason::InferenceNotRun => {
                            f.write_str("upstream type inference has not run")?
                        }
                        AnnotationReason::ValueDependent => {
                            f.write_str("the export's value depends on inputs")?
                        }
                        AnnotationReason::InferenceFailed => {
                            f.write_str("upstream inference failed")?
                        }
                        AnnotationReason::MissingValue => {
                            f.write_str("the export type is indeterminate")?
                        }
                        AnnotationReason::NoProjection => f.write_str(
                            "a conversion in the export has no metadata type projection",
                        )?,
                        AnnotationReason::ProhibitedSecret => {
                            f.write_str("the export contains a prohibited secret value")?
                        }
                        AnnotationReason::InvalidProjection => f.write_str(
                            "the reference cannot select a value from the export's type",
                        )?,
                        AnnotationReason::UnrepresentableType => {
                            f.write_str("the export has no consumer value-type representation")?
                        }
                        AnnotationReason::SinkUnavailable => {
                            f.write_str("this configuration has no type schema for that sink")?
                        }
                    }
                }
                match advice.as_ref() {
                    UpstreamAssignmentAdvice::Omitted(_) => Ok(()),
                    UpstreamAssignmentAdvice::AnnotateLengthableExport { export, reexport } => {
                        write!(
                            f,
                            "; annotate the {} export `{}` with its String, list, or map type",
                            if *reexport {
                                "re-exporting"
                            } else {
                                "upstream"
                            },
                            DiagnosticText::new(export)
                        )
                    }
                    UpstreamAssignmentAdvice::AnnotateValueExport { export, reexport } => write!(
                        f,
                        "; annotate the {} export `{}` with a core type that describes its value",
                        if *reexport {
                            "re-exporting"
                        } else {
                            "upstream"
                        },
                        DiagnosticText::new(export)
                    ),
                    UpstreamAssignmentAdvice::AnnotateScalarExport { export, reexport } => write!(
                        f,
                        "; annotate the {} export with its scalar type, e.g. `{export}: String = ...`",
                        if *reexport {
                            "re-exporting"
                        } else {
                            "upstream"
                        },
                        export = DiagnosticText::new(export)
                    ),
                    UpstreamAssignmentAdvice::AnnotateEnumExport {
                        export,
                        identity,
                        variant,
                    } => write!(
                        f,
                        "; annotate the upstream export and use its enum value: `{export}: {identity} = {identity}.{variant}`",
                        export = DiagnosticText::new(export),
                        identity = DiagnosticText::new(identity.to_string()),
                        variant = DiagnosticText::new(variant)
                    ),
                    UpstreamAssignmentAdvice::AnnotateExport { export, annotation } => write!(
                        f,
                        "; annotate the upstream export: `{export}: {annotation} = ...`",
                        export = DiagnosticText::new(export),
                        annotation = DiagnosticText::new(annotation)
                    ),
                    UpstreamAssignmentAdvice::AnnotateReexport { export, annotation } => write!(
                        f,
                        "; annotate the re-exporting export: `{export}: {annotation} = ...`",
                        export = DiagnosticText::new(export),
                        annotation = DiagnosticText::new(annotation)
                    ),
                    UpstreamAssignmentAdvice::ConvertAtUse {
                        attribute,
                        source,
                        target,
                    } => write!(
                        f,
                        "; use an explicit conversion at the use site: `{attribute} = {source} as {target}`",
                        attribute = DiagnosticText::new(attribute),
                        source = DiagnosticText::new(source),
                        target = DiagnosticText::new(target)
                    ),
                }
            }
        }
    }
}
impl crate::resource::InsideSecret for UpstreamAssignmentFinding {
    fn inside_secret(self) -> Self {
        match self {
            Self::AtResourceAttribute { attribute, finding } => Self::AtResourceAttribute {
                attribute,
                finding: Box::new((*finding).inside_secret()),
            },
            Self::AtFunction { context, finding } => Self::AtFunction {
                context,
                finding: Box::new((*finding).inside_secret()),
            },
            Self::Mismatch { types, source: _ } => Self::Mismatch {
                types,
                source: crate::schema::SECRET_VALUE_MASK.into(),
            },
            Self::AnnotationRequired {
                source: _,
                expected,
                reason,
                mut advice,
            } => {
                if let UpstreamAssignmentAdvice::ConvertAtUse { source, .. } = &mut *advice {
                    *source = crate::schema::SECRET_VALUE_MASK.into();
                }
                Self::AnnotationRequired {
                    source: crate::schema::SECRET_VALUE_MASK.into(),
                    expected,
                    reason,
                    advice,
                }
            }
        }
    }
}
impl std::error::Error for UpstreamAssignmentFinding {}

impl UpstreamAssignmentSource {
    pub(crate) fn new(
        export_type: &UpstreamExportType,
        binding: String,
        export: String,
        segments: Vec<PathSegment>,
    ) -> Self {
        Self {
            export_type: export_type.clone(),
            binding,
            export,
            use_path: UpstreamUsePath::Export,
            flow: Vec::new(),
            segments: segments
                .into_iter()
                .map(UpstreamSelection::Access)
                .collect(),
        }
    }
    pub(crate) fn extend(&mut self, segments: &[PathSegment]) {
        if let Some(previous) = self.flow.last() {
            let result = previous
                .result
                .as_ref()
                .and_then(|ty| super::narrow_type_expr(ty, segments, None));
            self.flow.push(UpstreamValueStep {
                operation: UpstreamComputation::Selected(segments.to_vec()),
                input: 0,
                result,
            });
            return;
        }
        if let UpstreamUsePath::Binding(path) = &mut self.use_path {
            for segment in segments {
                segment.append_to_dot_string(path);
            }
        }
        self.segments
            .extend(segments.iter().cloned().map(UpstreamSelection::Access));
    }
    fn use_path(&self) -> Option<String> {
        match &self.use_path {
            UpstreamUsePath::Export => Some(self.path()),
            UpstreamUsePath::Binding(path) => Some(path.clone()),
            UpstreamUsePath::Unspellable => None,
        }
    }
    fn path(&self) -> String {
        let mut path = format!("{}.{}", self.binding, self.export);
        for segment in &self.segments {
            match segment {
                UpstreamSelection::Access(segment) => segment.append_to_dot_string(&mut path),
                UpstreamSelection::Element | UpstreamSelection::MapElement => {}
            }
        }
        path
    }
    pub(crate) fn iterable_element(&self) -> Self {
        let mut element = self.clone();
        if element.flow.last().is_some_and(|previous| {
            matches!(
                previous.operation,
                UpstreamComputation::List | UpstreamComputation::Map(_)
            )
        }) {
            element.flow.pop();
        } else if let Some(previous) = element.flow.last() {
            let result = match previous.result.as_ref() {
                Some(TypeExpr::List(inner) | TypeExpr::Map(inner)) => Some((**inner).clone()),
                Some(_) | None => None,
            };
            element.flow.push(UpstreamValueStep {
                operation: UpstreamComputation::Element,
                input: 0,
                result,
            });
        } else {
            element.segments.push(UpstreamSelection::Element);
        }
        element.use_path = UpstreamUsePath::Unspellable;
        element
    }
    fn iterable_map_element(&self) -> Self {
        let mut source = self.iterable_element();
        if let Some(selection @ UpstreamSelection::Element) = source.segments.last_mut() {
            *selection = UpstreamSelection::MapElement;
        }
        source
    }
    fn effective_segments(&self, root: &TypeExpr) -> Option<Vec<PathSegment>> {
        let mut ty = root.clone();
        let mut segments = Vec::new();
        for selection in &self.segments {
            let segment = match selection {
                UpstreamSelection::Access(segment) => segment.clone(),
                UpstreamSelection::MapElement => PathSegment::Subscript {
                    index: Subscript::Str {
                        key: "__element__".into(),
                    },
                },
                UpstreamSelection::Element => match ty {
                    TypeExpr::List(_) => PathSegment::Subscript {
                        index: Subscript::Int { index: 0 },
                    },
                    TypeExpr::Map(_) => PathSegment::Subscript {
                        index: Subscript::Str {
                            key: "__element__".into(),
                        },
                    },
                    TypeExpr::String
                    | TypeExpr::Bool
                    | TypeExpr::Int
                    | TypeExpr::Float
                    | TypeExpr::Duration
                    | TypeExpr::Simple(_)
                    | TypeExpr::UnloadedSchemaType(_)
                    | TypeExpr::SchemaType { .. }
                    | TypeExpr::Ref(_)
                    | TypeExpr::DottedUnresolved(_)
                    | TypeExpr::Struct { .. }
                    | TypeExpr::StringLiteral(_)
                    | TypeExpr::Union(_) => return None,
                },
            };
            ty = super::narrow_type_expr(&ty, std::slice::from_ref(&segment), None)?;
            segments.push(segment);
        }
        Some(segments)
    }
    pub(crate) fn display_type(&self) -> String {
        match self.export_type.read_type() {
            UpstreamExportRead::Declared { ty } | UpstreamExportRead::Inferred { ty, .. } => self
                .effective_segments(ty.type_expr())
                .and_then(|segments| super::narrow_type_expr(ty.type_expr(), &segments, None))
                .map_or_else(|| "unavailable upstream type".into(), |ty| ty.to_string()),
            UpstreamExportRead::ValueDependent { .. } | UpstreamExportRead::Unchecked { .. } => {
                "unavailable upstream type".into()
            }
        }
    }
    pub(crate) fn check(
        &self,
        sink: AssignmentSink<'_, Compiled>,
        site: UpstreamAssignmentSite<'_>,
    ) -> UpstreamAssignmentCheck {
        self.check_target(UpstreamAssignmentTarget::Value(sink), site)
    }
    fn check_target(
        &self,
        target: UpstreamAssignmentTarget<'_>,
        site: UpstreamAssignmentSite<'_>,
    ) -> UpstreamAssignmentCheck {
        if let UpstreamExportRead::Declared { ty } | UpstreamExportRead::Inferred { ty, .. } =
            self.export_type.read_type()
            && self.effective_segments(ty.type_expr()).is_none()
        {
            return UpstreamAssignmentCheck::ReferenceInvalid(UpstreamProjectionError::Export {
                source: self.path(),
                root: ty.type_expr().clone(),
            });
        }
        match self.export_type.read_type() {
            UpstreamExportRead::Unchecked {
                reason: UpstreamUncheckedReason::MissingValue,
                ..
            } => return UpstreamAssignmentCheck::Deferred,
            UpstreamExportRead::Declared { .. } | UpstreamExportRead::Inferred { .. }
                if self.flow.last().is_some_and(|step| step.result.is_none())
                    && self.flow.iter().any(|step| {
                        step.result.is_none()
                            && matches!(
                                step.operation,
                                UpstreamComputation::Builtin(_)
                                    | UpstreamComputation::BuiltinResult(_)
                            )
                    }) =>
            {
                return UpstreamAssignmentCheck::Deferred;
            }
            UpstreamExportRead::Declared { .. }
            | UpstreamExportRead::Inferred { .. }
            | UpstreamExportRead::ValueDependent { .. }
            | UpstreamExportRead::Unchecked { .. } => {}
        }
        match target {
            UpstreamAssignmentTarget::Value(sink) => {
                UpstreamAssignmentCheck::from_result(self.judge_flow(self.flow.len(), sink, site))
            }
            UpstreamAssignmentTarget::Shape(shape) => self.judge_source_shape(shape),
            UpstreamAssignmentTarget::Unavailable(expected) => match self.export_type.read_type() {
                UpstreamExportRead::Declared { .. } | UpstreamExportRead::Inferred { .. } => {
                    UpstreamAssignmentCheck::Deferred
                }
                UpstreamExportRead::ValueDependent { .. }
                | UpstreamExportRead::Unchecked { .. } => {
                    UpstreamAssignmentCheck::Rejected(self.without_advice(
                        expected.into(),
                        AnnotationReason::SinkUnavailable,
                        AdviceOmission::UnavailableType,
                    ))
                }
            },
        }
    }
    pub(crate) fn check_shape(&self, shape: UpstreamShapeRequirement) -> UpstreamAssignmentCheck {
        self.check_target(
            UpstreamAssignmentTarget::Shape(shape),
            UpstreamAssignmentSite::Boundary,
        )
    }
    fn judge_source_shape(&self, shape: UpstreamShapeRequirement) -> UpstreamAssignmentCheck {
        match self.export_type.read_type() {
            UpstreamExportRead::Declared { .. } | UpstreamExportRead::Inferred { .. } => {}
            UpstreamExportRead::ValueDependent { .. } | UpstreamExportRead::Unchecked { .. } => {
                let constructed_member = self.flow.iter().any(|step| match step.operation {
                    UpstreamComputation::List | UpstreamComputation::Map(_) => true,
                    UpstreamComputation::Interpolation
                    | UpstreamComputation::Builtin(_)
                    | UpstreamComputation::BuiltinResult(_)
                    | UpstreamComputation::Opaque
                    | UpstreamComputation::Integer
                    | UpstreamComputation::Selected(_)
                    | UpstreamComputation::Element => false,
                });
                return UpstreamAssignmentCheck::from_result(self.judge_shape(
                    if constructed_member {
                        UpstreamShapeRequirement::Any
                    } else {
                        shape
                    },
                ));
            }
        }
        if let Some(step) = self.flow.last() {
            let constructed_shape = match &step.operation {
                UpstreamComputation::List => Some(TypeExpr::List(Box::new(TypeExpr::String))),
                UpstreamComputation::Map(_) => Some(TypeExpr::Map(Box::new(TypeExpr::String))),
                UpstreamComputation::Interpolation
                | UpstreamComputation::Builtin(_)
                | UpstreamComputation::BuiltinResult(_)
                | UpstreamComputation::Opaque
                | UpstreamComputation::Integer
                | UpstreamComputation::Selected(_)
                | UpstreamComputation::Element => None,
            };
            if let Some(ty) = constructed_shape {
                return if shape.accepts(&ty) {
                    UpstreamAssignmentCheck::TypeChecked
                } else {
                    UpstreamAssignmentCheck::Rejected(UpstreamAssignmentFinding::Mismatch {
                        source: self.path(),
                        types: MismatchTypeNames::for_names(shape.name().into(), ty.to_string()),
                    })
                };
            }
        }
        if let Some(step) = self.flow.last()
            && let Some(ty) = &step.result
        {
            return if shape.accepts(ty) {
                UpstreamAssignmentCheck::TypeChecked
            } else {
                UpstreamAssignmentCheck::Rejected(UpstreamAssignmentFinding::Mismatch {
                    source: self.path(),
                    types: MismatchTypeNames::for_names(shape.name().into(), ty.to_string()),
                })
            };
        }
        UpstreamAssignmentCheck::from_result(self.judge(
            UpstreamAssignmentTarget::Shape(shape),
            UpstreamAssignmentSite::Boundary,
        ))
    }
    pub(crate) fn unavailable_sink(&self, expected: String) -> UpstreamAssignmentCheck {
        self.check_target(
            UpstreamAssignmentTarget::Unavailable(&expected),
            UpstreamAssignmentSite::Boundary,
        )
    }
    fn judge_flow(
        &self,
        count: usize,
        sink: AssignmentSink<'_, Compiled>,
        site: UpstreamAssignmentSite<'_>,
    ) -> Result<(), UpstreamAssignmentFinding> {
        if count == 0 {
            return self.judge(UpstreamAssignmentTarget::Value(sink), site);
        }
        let step = &self.flow[count - 1];
        match &step.operation {
            UpstreamComputation::List => {
                if let Some(list) = sink.list_input()
                    && let Some(element) = list.collection_element()
                {
                    return self.judge_flow(count - 1, element, UpstreamAssignmentSite::Boundary);
                }
            }
            UpstreamComputation::Map(keys) => {
                if let Some(key) = keys.get(step.input)
                    && let Some(field) = sink.authored_map_field(key, keys)
                {
                    return self.judge_flow(count - 1, field, UpstreamAssignmentSite::Boundary);
                }
            }
            UpstreamComputation::Integer => {
                let ty = super::lift_type_expr(&TypeExpr::Int).expect("core Int");
                self.judge_flow(
                    count - 1,
                    ty.assignment_sink(sink.custom_type_catalog()),
                    UpstreamAssignmentSite::Boundary,
                )?;
            }
            UpstreamComputation::Builtin(_)
            | UpstreamComputation::BuiltinResult(_)
            | UpstreamComputation::Interpolation
            | UpstreamComputation::Opaque
            | UpstreamComputation::Selected(_)
            | UpstreamComputation::Element => {}
        }
        if matches!(step.operation, UpstreamComputation::Opaque) {
            let reason = match self.export_type.read_type() {
                UpstreamExportRead::Declared { .. } | UpstreamExportRead::Inferred { .. } => None,
                UpstreamExportRead::ValueDependent { .. } => Some(AnnotationReason::ValueDependent),
                UpstreamExportRead::Unchecked {
                    reason,
                    description,
                } => Some(Self::reason(reason, description)),
            };
            if let Some(reason) = reason {
                return Err(self.without_advice(
                    sink.resolved_type_name(),
                    reason,
                    AdviceOmission::UnavailableType,
                ));
            }
        }
        let Some(ty) = &step.result else {
            return Err(self.without_advice(
                sink.resolved_type_name(),
                AnnotationReason::ValueDependent,
                AdviceOmission::UnavailableType,
            ));
        };
        let construction = match &step.operation {
            UpstreamComputation::Interpolation => true,
            UpstreamComputation::Builtin(Some(builtin)) => matches!(
                builtin.result_typing(),
                crate::builtins::BuiltinResultTyping::ConstructedString
                    | crate::builtins::BuiltinResultTyping::ConstructedStringList
            ),
            UpstreamComputation::Builtin(None)
            | UpstreamComputation::BuiltinResult(_)
            | UpstreamComputation::Opaque
            | UpstreamComputation::Integer
            | UpstreamComputation::List
            | UpstreamComputation::Map(_)
            | UpstreamComputation::Selected(_)
            | UpstreamComputation::Element => false,
        };
        let Some(actual) = super::lift_type_expr(ty) else {
            return Err(self.without_advice(
                sink.resolved_type_name(),
                AnnotationReason::UnrepresentableType,
                AdviceOmission::UnavailableType,
            ));
        };
        let constructed_sink = construction.then(|| core_annotation_type(*sink, 64));
        let constructed_sink = constructed_sink.as_ref().and_then(super::lift_type_expr);
        let target = match &constructed_sink {
            Some(target) => AssignmentSink::annotation(target, sink.custom_type_catalog()),
            None => sink,
        };
        match crate::schema::TypeInSchema::schemaless(&actual).assignment_to(target) {
            TypeAssignability::Assignable => Ok(()),
            TypeAssignability::Mismatch => Err(UpstreamAssignmentFinding::Mismatch {
                source: self.path(),
                types: MismatchTypeNames::for_types(
                    *sink,
                    crate::schema::TypeInSchema::schemaless(&actual),
                ),
            }),
            TypeAssignability::Unchecked(_) => Err(self.without_advice(
                sink.resolved_type_name(),
                AnnotationReason::UnrepresentableType,
                AdviceOmission::UnavailableType,
            )),
        }
    }

    pub(crate) fn unrepresented_type(&self, expected: String) -> UpstreamAssignmentFinding {
        self.without_advice(
            expected,
            AnnotationReason::UnrepresentableType,
            AdviceOmission::UnavailableType,
        )
    }
    fn without_advice(
        &self,
        expected: String,
        reason: AnnotationReason,
        omission: AdviceOmission,
    ) -> UpstreamAssignmentFinding {
        UpstreamAssignmentFinding::AnnotationRequired {
            source: self.path(),
            expected,
            reason,
            advice: Box::new(UpstreamAssignmentAdvice::Omitted(omission)),
        }
    }
    fn judge(
        &self,
        target: UpstreamAssignmentTarget<'_>,
        site: UpstreamAssignmentSite<'_>,
    ) -> Result<(), UpstreamAssignmentFinding> {
        let sink = match target {
            UpstreamAssignmentTarget::Value(sink) => sink,
            UpstreamAssignmentTarget::Shape(shape) => return self.judge_shape(shape),
            UpstreamAssignmentTarget::Unavailable(expected) => {
                return Err(self.without_advice(
                    expected.into(),
                    AnnotationReason::SinkUnavailable,
                    AdviceOmission::UnavailableType,
                ));
            }
        };
        let source = self.path();
        let expected = sink.resolved_type_name();
        let annotation = || annotation_spelling(*sink);
        let finding = |reason, advice| UpstreamAssignmentFinding::AnnotationRequired {
            source: source.clone(),
            expected: expected.clone(),
            reason,
            advice: Box::new(advice),
        };
        let annotate = |reason, annotation| {
            finding(
                reason,
                UpstreamAssignmentAdvice::AnnotateExport {
                    export: self.export.clone(),
                    annotation,
                },
            )
        };
        let convert = |reason| {
            let source = self.use_path()?;
            match (site, named_scalar(sink)) {
                (UpstreamAssignmentSite::ResourceAttribute(attribute), Some(target)) => {
                    Some(finding(
                        reason,
                        UpstreamAssignmentAdvice::ConvertAtUse {
                            attribute: attribute.to_string(),
                            source,
                            target,
                        },
                    ))
                }
                (
                    UpstreamAssignmentSite::Boundary | UpstreamAssignmentSite::Interpolation,
                    Some(_),
                )
                | (UpstreamAssignmentSite::ResourceAttribute(_), None)
                | (
                    UpstreamAssignmentSite::Boundary | UpstreamAssignmentSite::Interpolation,
                    None,
                ) => None,
            }
        };
        match self.export_type.read_type() {
            UpstreamExportRead::Declared { ty } => self.known_assignment(ty.type_expr(), sink),
            UpstreamExportRead::Inferred { ty, origin } => {
                let Some(segments) = self.effective_segments(ty.type_expr()) else {
                    return Err(self.without_advice(
                        expected,
                        AnnotationReason::InvalidProjection,
                        AdviceOmission::PartialProjection,
                    ));
                };
                let Some(selected) = super::narrow_type_expr(ty.type_expr(), &segments, None)
                else {
                    return Err(self.without_advice(
                        expected,
                        AnnotationReason::InvalidProjection,
                        AdviceOmission::PartialProjection,
                    ));
                };
                if matches!(selected, TypeExpr::String) && named_scalar(sink).is_some() {
                    if !shape_can_hold(
                        &UpstreamExportShape::String,
                        &core_annotation_type(*sink, 64),
                    ) {
                        return self.known_assignment(ty.type_expr(), sink);
                    }
                    let advice = match origin.selected(&segments) {
                        UpstreamValueOrigin::ConstructedString(value) => {
                            match enum_value(*sink, value) {
                                Some((identity, variant)) => Some(finding(
                                    AnnotationReason::InferredString,
                                    UpstreamAssignmentAdvice::AnnotateEnumExport {
                                        export: self.export.clone(),
                                        identity,
                                        variant,
                                    },
                                )),
                                None if enum_sink(*sink) => None,
                                None => annotation().map(|leaf| {
                                    annotate(
                                        AnnotationReason::InferredString,
                                        container_annotation(ty.type_expr(), &segments, leaf),
                                    )
                                }),
                            }
                        }
                        UpstreamValueOrigin::Constructed if enum_sink(*sink) => None,
                        UpstreamValueOrigin::Constructed => annotation().map(|leaf| {
                            annotate(
                                AnnotationReason::InferredString,
                                container_annotation(ty.type_expr(), &segments, leaf),
                            )
                        }),
                        UpstreamValueOrigin::ForwardedAttribute => {
                            convert(AnnotationReason::InferredString)
                        }
                        UpstreamValueOrigin::List(_)
                        | UpstreamValueOrigin::Map(_)
                        | UpstreamValueOrigin::Unavailable => None,
                    };
                    return advice.map_or_else(|| self.known_assignment(ty.type_expr(), sink), Err);
                }
                self.known_assignment(ty.type_expr(), sink)
            }
            UpstreamExportRead::ValueDependent {
                reason: _,
                description,
            } => Err(self.unchecked_assignment(
                sink,
                site,
                AnnotationReason::ValueDependent,
                description,
            )),
            UpstreamExportRead::Unchecked {
                reason,
                description,
            } => {
                let reason = Self::reason(reason, description);
                Err(self.unchecked_assignment(sink, site, reason, description))
            }
        }
    }
    fn reason(
        reason: UpstreamUncheckedReason<'_>,
        description: &UpstreamExportDescription,
    ) -> AnnotationReason {
        let provider = description.unavailable_provider.clone();
        let attribute = description
            .attribute_provider
            .as_ref()
            .zip(description.unavailable_provider.as_ref())
            .is_some_and(|(actual, missing)| actual == missing);
        match reason {
            UpstreamUncheckedReason::NonInferableBinding { .. } => {
                AnnotationReason::NonInferableBinding
            }
            UpstreamUncheckedReason::SchemaUnavailable { binding } => {
                AnnotationReason::SchemaUnavailable {
                    provider,
                    binding: binding.into(),
                    attribute,
                }
            }
            UpstreamUncheckedReason::CustomTypeSchemaUnavailable { identity } => {
                AnnotationReason::CustomTypeSchemaUnavailable {
                    provider,
                    identity: identity.to_string(),
                }
            }
            UpstreamUncheckedReason::UnnameableInConsumer { reason, .. } => {
                AnnotationReason::UnnameableInConsumer {
                    provider,
                    type_name: reason.original().to_string(),
                    attribute,
                }
            }
            UpstreamUncheckedReason::InferenceNotRun => AnnotationReason::InferenceNotRun,
            UpstreamUncheckedReason::InferenceFailed(_) => AnnotationReason::InferenceFailed,
            UpstreamUncheckedReason::MissingValue => AnnotationReason::MissingValue,
            UpstreamUncheckedReason::NoProjection => AnnotationReason::NoProjection,
            UpstreamUncheckedReason::ProhibitedSecret => AnnotationReason::ProhibitedSecret,
        }
    }
    fn judge_shape(
        &self,
        shape: UpstreamShapeRequirement,
    ) -> Result<(), UpstreamAssignmentFinding> {
        let (reason, description) = match self.export_type.read_type() {
            UpstreamExportRead::Declared { ty } | UpstreamExportRead::Inferred { ty, .. } => {
                let selected = self
                    .effective_segments(ty.type_expr())
                    .and_then(|segments| super::narrow_type_expr(ty.type_expr(), &segments, None))
                    .ok_or_else(|| {
                        self.without_advice(
                            shape.name().into(),
                            AnnotationReason::InvalidProjection,
                            AdviceOmission::PartialProjection,
                        )
                    })?;
                return if shape.accepts(&selected) {
                    Ok(())
                } else {
                    Err(UpstreamAssignmentFinding::Mismatch {
                        source: self.path(),
                        types: MismatchTypeNames::for_names(
                            shape.name().into(),
                            selected.to_string(),
                        ),
                    })
                };
            }
            UpstreamExportRead::ValueDependent { description, .. } => {
                (AnnotationReason::ValueDependent, description)
            }
            UpstreamExportRead::Unchecked {
                reason,
                description,
            } => (Self::reason(reason, description), description),
        };
        let example = match shape {
            UpstreamShapeRequirement::List | UpstreamShapeRequirement::Collection => {
                TypeExpr::List(Box::new(TypeExpr::String))
            }
            UpstreamShapeRequirement::Map => TypeExpr::Map(Box::new(TypeExpr::String)),
            UpstreamShapeRequirement::Lengthable | UpstreamShapeRequirement::Any => {
                TypeExpr::String
            }
        };
        let catalog = crate::parser::ProviderCustomTypes::default();
        let target = super::lift_type_expr(&example).expect("core annotation");
        let mut finding = self.unchecked_assignment(
            target.assignment_sink(&catalog),
            UpstreamAssignmentSite::Boundary,
            reason,
            description,
        );
        if let UpstreamAssignmentFinding::AnnotationRequired { expected, .. } = &mut finding {
            *expected = shape.name().into();
        }
        if shape == UpstreamShapeRequirement::Lengthable
            && let UpstreamAssignmentFinding::AnnotationRequired { advice, reason, .. } =
                &mut finding
            && matches!(
                advice.as_ref(),
                UpstreamAssignmentAdvice::AnnotateExport { .. }
                    | UpstreamAssignmentAdvice::AnnotateReexport { .. }
            )
        {
            **advice = UpstreamAssignmentAdvice::AnnotateLengthableExport {
                export: self.export.clone(),
                reexport: matches!(reason, AnnotationReason::NonInferableBinding),
            };
        }
        if shape == UpstreamShapeRequirement::Any
            && let UpstreamAssignmentFinding::AnnotationRequired { advice, reason, .. } =
                &mut finding
            && matches!(
                reason,
                AnnotationReason::NonInferableBinding
                    | AnnotationReason::ValueDependent
                    | AnnotationReason::SchemaUnavailable { .. }
                    | AnnotationReason::CustomTypeSchemaUnavailable { .. }
                    | AnnotationReason::UnnameableInConsumer { .. }
            )
        {
            **advice = UpstreamAssignmentAdvice::AnnotateValueExport {
                export: self.export.clone(),
                reexport: matches!(reason, AnnotationReason::NonInferableBinding),
            };
        }
        Err(finding)
    }
    fn unchecked_assignment(
        &self,
        sink: AssignmentSink<'_, Compiled>,
        site: UpstreamAssignmentSite<'_>,
        reason: AnnotationReason,
        description: &UpstreamExportDescription,
    ) -> UpstreamAssignmentFinding {
        let source = self.path();
        let supports_conversion = match &reason {
            AnnotationReason::NonInferableBinding
            | AnnotationReason::SchemaUnavailable { .. }
            | AnnotationReason::CustomTypeSchemaUnavailable { .. }
            | AnnotationReason::UnnameableInConsumer { .. } => true,
            AnnotationReason::InferredString
            | AnnotationReason::InferenceNotRun
            | AnnotationReason::ValueDependent
            | AnnotationReason::InferenceFailed
            | AnnotationReason::MissingValue
            | AnnotationReason::NoProjection
            | AnnotationReason::ProhibitedSecret
            | AnnotationReason::InvalidProjection
            | AnnotationReason::UnrepresentableType
            | AnnotationReason::SinkUnavailable => false,
        };
        let conversion = (|| {
            if !supports_conversion {
                return None;
            }
            let source = self.use_path()?;
            match (site, named_scalar(sink)) {
                (UpstreamAssignmentSite::ResourceAttribute(attribute), Some(target)) => {
                    Some(UpstreamAssignmentAdvice::ConvertAtUse {
                        attribute: attribute.into(),
                        source,
                        target,
                    })
                }
                (
                    UpstreamAssignmentSite::Boundary | UpstreamAssignmentSite::Interpolation,
                    Some(_),
                )
                | (UpstreamAssignmentSite::ResourceAttribute(_), None)
                | (
                    UpstreamAssignmentSite::Boundary | UpstreamAssignmentSite::Interpolation,
                    None,
                ) => None,
            }
        })();
        let advice = conversion.unwrap_or_else(|| {
            if matches!(
                reason,
                AnnotationReason::InferenceFailed
                    | AnnotationReason::MissingValue
                    | AnnotationReason::NoProjection
                    | AnnotationReason::ProhibitedSecret
                    | AnnotationReason::InvalidProjection
                    | AnnotationReason::UnrepresentableType
                    | AnnotationReason::SinkUnavailable
            ) {
                return UpstreamAssignmentAdvice::Omitted(AdviceOmission::UnavailableType);
            }
            if has_core_annotation_conflict(*sink, 64) {
                return UpstreamAssignmentAdvice::Omitted(AdviceOmission::IncompatibleCoreType);
            }
            let core = if matches!(site, UpstreamAssignmentSite::Interpolation) {
                TypeExpr::String
            } else {
                core_annotation_type(*sink, 64)
            };
            let Some(lifted) = super::lift_type_expr(&core) else {
                return UpstreamAssignmentAdvice::Omitted(AdviceOmission::UnavailableType);
            };
            if !matches!(
                crate::schema::TypeInSchema::schemaless(&lifted).assignment_to(sink),
                TypeAssignability::Assignable
            ) {
                return UpstreamAssignmentAdvice::Omitted(AdviceOmission::IncompatibleCoreType);
            }
            if !matches!(reason, AnnotationReason::NonInferableBinding)
                && self.segments.iter().any(|segment| {
                    matches!(
                        segment,
                        UpstreamSelection::Access(PathSegment::Field { .. })
                    )
                })
            {
                return UpstreamAssignmentAdvice::Omitted(AdviceOmission::PartialProjection);
            }
            let mut annotation = core;
            for selection in self.segments.iter().rev() {
                annotation = match selection {
                    UpstreamSelection::Element
                    | UpstreamSelection::Access(PathSegment::Subscript {
                        index: Subscript::Int { .. },
                    }) => TypeExpr::List(Box::new(annotation)),
                    UpstreamSelection::MapElement
                    | UpstreamSelection::Access(PathSegment::Subscript {
                        index: Subscript::Str { .. },
                    }) => TypeExpr::Map(Box::new(annotation)),
                    UpstreamSelection::Access(PathSegment::Field { name: _ }) => {
                        TypeExpr::Map(Box::new(annotation))
                    }
                };
            }
            if !shape_can_hold(&description.shape, &annotation) {
                return UpstreamAssignmentAdvice::Omitted(AdviceOmission::ExportShapeConflict);
            }
            let export = self.export.clone();
            if matches!(site, UpstreamAssignmentSite::Interpolation) && self.segments.is_empty() {
                return UpstreamAssignmentAdvice::AnnotateScalarExport {
                    export,
                    reexport: matches!(reason, AnnotationReason::NonInferableBinding),
                };
            }
            let annotation = annotation.to_string();
            if matches!(reason, AnnotationReason::NonInferableBinding) {
                UpstreamAssignmentAdvice::AnnotateReexport { export, annotation }
            } else {
                UpstreamAssignmentAdvice::AnnotateExport { export, annotation }
            }
        });
        UpstreamAssignmentFinding::AnnotationRequired {
            source,
            expected: sink.resolved_type_name(),
            reason,
            advice: Box::new(advice),
        }
    }
    fn known_assignment(
        &self,
        root: &TypeExpr,
        sink: AssignmentSink<'_, Compiled>,
    ) -> Result<(), UpstreamAssignmentFinding> {
        let Some(segments) = self.effective_segments(root) else {
            return Err(self.without_advice(
                sink.resolved_type_name(),
                AnnotationReason::InvalidProjection,
                AdviceOmission::PartialProjection,
            ));
        };
        let Some(selected) = super::narrow_type_expr(root, &segments, None) else {
            return Err(self.without_advice(
                sink.resolved_type_name(),
                AnnotationReason::InvalidProjection,
                AdviceOmission::PartialProjection,
            ));
        };
        let Some(source) = super::lift_type_expr(&selected) else {
            return Err(self.without_advice(
                sink.resolved_type_name(),
                AnnotationReason::UnrepresentableType,
                AdviceOmission::UnavailableType,
            ));
        };
        match crate::schema::TypeInSchema::schemaless(&source).assignment_to(sink) {
            TypeAssignability::Mismatch => Err(UpstreamAssignmentFinding::Mismatch {
                source: self.path(),
                types: MismatchTypeNames::for_types(
                    *sink,
                    crate::schema::TypeInSchema::schemaless(&source),
                ),
            }),
            TypeAssignability::Assignable => Ok(()),
            TypeAssignability::Unchecked(_) => Err(self.without_advice(
                sink.resolved_type_name(),
                AnnotationReason::UnrepresentableType,
                AdviceOmission::UnavailableType,
            )),
        }
    }
}

fn shape_can_hold(shape: &UpstreamExportShape, ty: &TypeExpr) -> bool {
    use UpstreamExportShape as Shape;
    if matches!(shape, Shape::Unavailable) {
        return true;
    }
    match ty {
        TypeExpr::List(inner) => match shape {
            Shape::List(values) => values.iter().all(|value| shape_can_hold(value, inner)),
            Shape::Unavailable
            | Shape::Map(_)
            | Shape::String
            | Shape::Int
            | Shape::Float
            | Shape::Bool
            | Shape::Duration => false,
        },
        TypeExpr::Map(inner) => match shape {
            Shape::Map(values) => values.iter().all(|(_, value)| shape_can_hold(value, inner)),
            Shape::Unavailable
            | Shape::List(_)
            | Shape::String
            | Shape::Int
            | Shape::Float
            | Shape::Bool
            | Shape::Duration => false,
        },
        TypeExpr::Struct { fields } => match shape {
            Shape::Map(values) => {
                values.len() == fields.len()
                    && fields.iter().all(|(name, ty)| {
                        values
                            .iter()
                            .find(|(key, _)| key == name)
                            .is_some_and(|(_, value)| shape_can_hold(value, ty))
                    })
            }
            Shape::Unavailable
            | Shape::List(_)
            | Shape::String
            | Shape::Int
            | Shape::Float
            | Shape::Bool
            | Shape::Duration => false,
        },
        TypeExpr::Union(members) => members.iter().any(|member| shape_can_hold(shape, member)),
        TypeExpr::String | TypeExpr::StringLiteral(_) => matches!(shape, Shape::String),
        TypeExpr::Int => matches!(shape, Shape::Int),
        TypeExpr::Float => matches!(shape, Shape::Float),
        TypeExpr::Bool => matches!(shape, Shape::Bool),
        TypeExpr::Duration => matches!(shape, Shape::Duration),
        TypeExpr::Simple(_)
        | TypeExpr::UnloadedSchemaType(_)
        | TypeExpr::SchemaType { .. }
        | TypeExpr::Ref(_)
        | TypeExpr::DottedUnresolved(_) => false,
    }
}

fn has_core_annotation_conflict(
    ty: crate::schema::TypeInSchema<'_, Compiled>,
    depth: usize,
) -> bool {
    let Some(depth) = depth.checked_sub(1) else {
        return true;
    };
    let Ok(resolved) = ty.resolve() else {
        return true;
    };
    match resolved.as_attr().kind() {
        AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::UnloadedSchemaType(_)
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::Ref(_) => true,
        AttrTypeKind::Union(_) => {
            crate::schema::union_members_with_defs(resolved.as_attr(), ty.definitions()).is_none_or(
                |members| {
                    members.iter().any(|member| {
                        member.is_none_or(|member| {
                            has_core_annotation_conflict(
                                member.as_attr().in_schema(ty.definitions()),
                                depth,
                            )
                        })
                    })
                },
            )
        }
        AttrTypeKind::List { element_type, .. } => {
            has_core_annotation_conflict(element_type.in_schema(ty.definitions()), depth)
        }
        AttrTypeKind::Map { value, .. } => {
            has_core_annotation_conflict(value.in_schema(ty.definitions()), depth)
        }
        AttrTypeKind::Struct { fields, .. } => fields.iter().any(|field| {
            has_core_annotation_conflict(field.field_type.in_schema(ty.definitions()), depth)
        }),
        AttrTypeKind::String { .. }
        | AttrTypeKind::Reference { .. }
        | AttrTypeKind::Enum { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration => false,
    }
}

fn core_annotation_type(ty: crate::schema::TypeInSchema<'_, Compiled>, depth: usize) -> TypeExpr {
    let Some(depth) = depth.checked_sub(1) else {
        return TypeExpr::String;
    };
    let Ok(resolved) = ty.resolve() else {
        return TypeExpr::String;
    };
    match resolved.as_attr().kind() {
        AttrTypeKind::String { .. }
        | AttrTypeKind::Reference { .. }
        | AttrTypeKind::Enum { .. }
        | AttrTypeKind::StringLiteralSet { .. } => TypeExpr::String,
        AttrTypeKind::Int { .. } => TypeExpr::Int,
        AttrTypeKind::Float { .. } => TypeExpr::Float,
        AttrTypeKind::Bool => TypeExpr::Bool,
        AttrTypeKind::Duration => TypeExpr::Duration,
        AttrTypeKind::List { element_type, .. } => TypeExpr::List(Box::new(core_annotation_type(
            element_type.in_schema(ty.definitions()),
            depth,
        ))),
        AttrTypeKind::Map { value, .. } => TypeExpr::Map(Box::new(core_annotation_type(
            value.in_schema(ty.definitions()),
            depth,
        ))),
        AttrTypeKind::Struct { fields, .. } => TypeExpr::Struct {
            fields: fields
                .iter()
                .map(|field| {
                    (
                        field.name.clone(),
                        core_annotation_type(field.field_type.in_schema(ty.definitions()), depth),
                    )
                })
                .collect(),
        },
        AttrTypeKind::Union(_members) => {
            let mut core = Vec::new();
            let members =
                crate::schema::union_members_with_defs(resolved.as_attr(), ty.definitions())
                    .expect("resolved union has members");
            for member in members.iter() {
                let member = member.map_or(TypeExpr::String, |member| {
                    core_annotation_type(member.as_attr().in_schema(ty.definitions()), depth)
                });
                if !core.contains(&member) {
                    core.push(member);
                }
            }
            if core.len() == 2 && core.contains(&TypeExpr::Int) && core.contains(&TypeExpr::Float) {
                TypeExpr::Int
            } else if core.len() == 1 {
                core.pop().expect("one core union member")
            } else {
                TypeExpr::Union(core)
            }
        }
        AttrTypeKind::UnloadedSchemaType(_)
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::Ref(_) => TypeExpr::String,
    }
}

fn named_scalar(sink: AssignmentSink<'_, Compiled>) -> Option<String> {
    let resolved = sink.resolve().ok()?;
    let attr = resolved.as_attr();
    let target = match attr.kind() {
        AttrTypeKind::String { identity_layer, .. } => {
            identity_layer.parts().identity.map(ToString::to_string)
        }
        AttrTypeKind::Reference { identity, .. } | AttrTypeKind::Enum { identity, .. } => {
            Some(identity.to_string())
        }
        AttrTypeKind::Int { identity_layer, .. } => {
            identity_layer.parts().identity.map(ToString::to_string)
        }
        AttrTypeKind::Float { binding, .. } => binding.identity().map(ToString::to_string),
        AttrTypeKind::UnloadedSchemaType(_)
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::List { .. }
        | AttrTypeKind::Map { .. }
        | AttrTypeKind::Struct { .. }
        | AttrTypeKind::Union(_)
        | AttrTypeKind::Ref(_) => None,
    }?;
    crate::parser::retained::conversion::diagnostic::resolve_target_from_catalog(
        &crate::parser::retained::conversion::diagnostic::ConversionTypePath::new(target.clone()),
        sink.custom_type_catalog(),
    )
    .ok()?;
    Some(target)
}
fn annotation_spelling(ty: crate::schema::TypeInSchema<'_, Compiled>) -> Option<String> {
    if let Some(spelling) = ty.writable_type_name() {
        return Some(spelling);
    }
    let resolved = ty.resolve().ok()?;
    match resolved.as_attr().kind() {
        AttrTypeKind::Struct { fields, .. } => Some(format!(
            "struct {{ {} }}",
            fields
                .iter()
                .map(|field| Some(format!(
                    "{}: {}",
                    field.name,
                    annotation_spelling(field.field_type.in_schema(ty.definitions()))?
                )))
                .collect::<Option<Vec<_>>>()?
                .join(", ")
        )),
        AttrTypeKind::UnloadedSchemaType(_)
        | AttrTypeKind::Reference { .. }
        | AttrTypeKind::String { .. }
        | AttrTypeKind::ResourceHandle { .. }
        | AttrTypeKind::StringLiteralSet { .. }
        | AttrTypeKind::Int { .. }
        | AttrTypeKind::Float { .. }
        | AttrTypeKind::Bool
        | AttrTypeKind::Duration
        | AttrTypeKind::Enum { .. }
        | AttrTypeKind::List { .. }
        | AttrTypeKind::Map { .. }
        | AttrTypeKind::Union(_)
        | AttrTypeKind::Ref(_) => None,
    }
}
fn container_annotation(root: &TypeExpr, segments: &[PathSegment], leaf: String) -> String {
    let Some((segment, rest)) = segments.split_first() else {
        return leaf;
    };
    match (root, segment) {
        (
            TypeExpr::List(inner),
            PathSegment::Subscript {
                index: Subscript::Int { .. },
            },
        ) => format!("list({})", container_annotation(inner, rest, leaf)),
        (
            TypeExpr::Map(inner),
            PathSegment::Field { .. }
            | PathSegment::Subscript {
                index: Subscript::Str { .. },
            },
        ) => format!("map({})", container_annotation(inner, rest, leaf)),
        (TypeExpr::Struct { fields }, PathSegment::Field { name }) => format!(
            "struct {{ {} }}",
            fields
                .iter()
                .map(|(field, ty)| format!(
                    "{field}: {}",
                    if field == name {
                        container_annotation(ty, rest, leaf.clone())
                    } else {
                        ty.to_string()
                    }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        (
            TypeExpr::String
            | TypeExpr::Bool
            | TypeExpr::Int
            | TypeExpr::Float
            | TypeExpr::Duration
            | TypeExpr::Simple(_)
            | TypeExpr::UnloadedSchemaType(_)
            | TypeExpr::SchemaType { .. }
            | TypeExpr::Ref(_)
            | TypeExpr::DottedUnresolved(_)
            | TypeExpr::StringLiteral(_)
            | TypeExpr::Union(_),
            PathSegment::Field { .. } | PathSegment::Subscript { .. },
        )
        | (
            TypeExpr::List(_),
            PathSegment::Field { .. }
            | PathSegment::Subscript {
                index: Subscript::Str { .. },
            },
        )
        | (
            TypeExpr::Map(_),
            PathSegment::Subscript {
                index: Subscript::Int { .. },
            },
        )
        | (TypeExpr::Struct { .. }, PathSegment::Subscript { .. }) => leaf,
    }
}

fn enum_value(
    ty: crate::schema::TypeInSchema<'_, Compiled>,
    value: &str,
) -> Option<(crate::schema::TypeIdentity, String)> {
    let resolved = ty.resolve().ok()?;
    let (identity, values, _aliases, _validate, spelling) = resolved.as_attr().enum_parts()?;
    if !values?.iter().any(|candidate| candidate == value) {
        return None;
    }
    let variant = spelling.dsl_for(value).into_owned();
    let mut chars = variant.chars();
    if !chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some((identity.clone(), variant))
}

fn enum_sink(ty: crate::schema::TypeInSchema<'_, Compiled>) -> bool {
    ty.resolve()
        .is_ok_and(|resolved| resolved.as_attr().enum_parts().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_4377_review1_missing_projection_and_lift_are_not_success() {
        use crate::static_type::{ConsumerExportStaticType, ConsumerResolvedType, StaticType};
        let catalog = crate::parser::ProviderCustomTypes::default();
        let target = crate::validation::lift_type_expr(&TypeExpr::Int).unwrap();
        for (ty, segments) in [
            (
                TypeExpr::Int,
                vec![PathSegment::Subscript {
                    index: Subscript::Int { index: 0 },
                }],
            ),
            (
                TypeExpr::Ref(crate::parser::ResourceTypePath::new("mock", "Missing")),
                vec![],
            ),
            (
                TypeExpr::DottedUnresolved(crate::parser::ResourceTypePath::new("other", "Id")),
                vec![],
            ),
            (
                TypeExpr::UnloadedSchemaType(
                    crate::schema::TypeIdentity::from_dotted("other.Id")
                        .try_into()
                        .unwrap(),
                ),
                vec![],
            ),
        ] {
            let export = UpstreamExportType::from_static(ConsumerExportStaticType::Inferred(
                StaticType::Known(ConsumerResolvedType::new(ty)),
            ));
            let invalid_projection = !segments.is_empty();
            let source = UpstreamAssignmentSource::new(&export, "up".into(), "x".into(), segments);
            let outcome = source.check(
                target.assignment_sink(&catalog),
                UpstreamAssignmentSite::Boundary,
            );
            if invalid_projection {
                assert!(matches!(
                    outcome,
                    UpstreamAssignmentCheck::ReferenceInvalid(_)
                ));
            } else {
                assert!(matches!(outcome, UpstreamAssignmentCheck::Rejected(_)));
            }
        }
    }

    #[test]
    fn issue_4377_string_decision_unloaded_type_has_no_string_escape() {
        use crate::static_type::{ConsumerExportStaticType, ConsumerResolvedType, StaticType};
        let catalog = crate::parser::ProviderCustomTypes::default();
        let unresolved = TypeExpr::UnloadedSchemaType(
            crate::schema::TypeIdentity::from_dotted("other.Id")
                .try_into()
                .unwrap(),
        );
        let mut outcomes = Vec::new();
        for state in [
            ConsumerExportStaticType::Declared(StaticType::Known(ConsumerResolvedType::new(
                unresolved.clone(),
            ))),
            ConsumerExportStaticType::Inferred(StaticType::Known(ConsumerResolvedType::new(
                unresolved,
            ))),
        ] {
            let export = UpstreamExportType::from_static(state);
            let source = UpstreamAssignmentSource::new(&export, "up".into(), "x".into(), vec![]);
            for (ty, site) in [
                (TypeExpr::String, UpstreamAssignmentSite::Boundary),
                (
                    (*crate::validation::INTERPOLATION_REF_SINK).clone(),
                    UpstreamAssignmentSite::Interpolation,
                ),
            ] {
                let sink = crate::validation::lift_type_expr(&ty).unwrap();
                outcomes.push((ty, source.check(sink.assignment_sink(&catalog), site)));
            }
        }
        assert!(
            outcomes
                .iter()
                .all(|(_, outcome)| matches!(outcome, UpstreamAssignmentCheck::Rejected(_))),
            "{outcomes:#?}"
        );
    }

    #[test]
    fn issue_4377_every_unavailable_reason_rejects_every_sink() {
        use crate::static_type::{
            ConsumerExportStaticType, ConsumerInferredUncheckedReason, InferenceError,
            NotInferableReason, StaticType, StaticTypeResolutionError, UnnameableInConsumer,
        };
        let unavailable = UnnameableInConsumer::new(
            TypeExpr::DottedUnresolved(crate::parser::ResourceTypePath::new("other", "Id")),
            StaticTypeResolutionError::UnknownCustomType {
                name: "other.Id".into(),
            },
        );
        let mut exports = vec![
            UpstreamExportType::inference_not_run(),
            UpstreamExportType::from_static(ConsumerExportStaticType::Declared(
                StaticType::Unchecked(unavailable.clone()),
            )),
        ];
        for reason in [
            ConsumerInferredUncheckedReason::NotInferable(
                NotInferableReason::NonInferableBinding {
                    binding: "base".into(),
                },
            ),
            ConsumerInferredUncheckedReason::NotInferable(NotInferableReason::SchemaUnavailable {
                binding: "r".into(),
            }),
            ConsumerInferredUncheckedReason::NotInferable(
                NotInferableReason::CustomTypeSchemaUnavailable {
                    identity: crate::schema::TypeIdentity::bare("Id"),
                },
            ),
            ConsumerInferredUncheckedReason::UnnameableInConsumer(unavailable),
            ConsumerInferredUncheckedReason::NotInferable(NotInferableReason::ValueDependent {
                reason: "value needed".into(),
            }),
            ConsumerInferredUncheckedReason::InferenceFailed(InferenceError::UnknownBinding {
                binding: "missing".into(),
            }),
            ConsumerInferredUncheckedReason::ProhibitedSecret,
            ConsumerInferredUncheckedReason::NoProjection,
        ] {
            exports.push(UpstreamExportType::from_static(
                ConsumerExportStaticType::Inferred(StaticType::Unchecked(reason)),
            ));
        }
        let catalog = crate::parser::ProviderCustomTypes::default();
        for export in exports {
            let source = UpstreamAssignmentSource::new(&export, "up".into(), "x".into(), vec![]);
            for ty in [
                TypeExpr::String,
                TypeExpr::Int,
                TypeExpr::Float,
                TypeExpr::Bool,
                TypeExpr::Duration,
                TypeExpr::List(Box::new(TypeExpr::String)),
                TypeExpr::Map(Box::new(TypeExpr::String)),
                TypeExpr::Struct {
                    fields: vec![("a".into(), TypeExpr::String)],
                },
                TypeExpr::StringLiteral("dev".into()),
            ] {
                let lifted = crate::validation::lift_type_expr(&ty).unwrap();
                let result = source.check(
                    lifted.assignment_sink(&catalog),
                    UpstreamAssignmentSite::Boundary,
                );
                assert!(
                    matches!(
                        result,
                        UpstreamAssignmentCheck::Rejected(
                            UpstreamAssignmentFinding::AnnotationRequired { .. }
                        )
                    ),
                    "{export:?} into {ty}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn issue_4377_indeterminate_exports_remain_pending_at_every_sink() {
        use crate::static_type::{
            ConsumerExportStaticType, ConsumerInferredUncheckedReason, NotInferableReason,
            StaticType,
        };
        let reason =
            ConsumerInferredUncheckedReason::NotInferable(NotInferableReason::MissingValue);
        let export = UpstreamExportType::from_static(ConsumerExportStaticType::Inferred(
            StaticType::Unchecked(reason),
        ));
        let source = UpstreamAssignmentSource::new(&export, "up".into(), "x".into(), vec![]);
        for ty in [
            TypeExpr::String,
            TypeExpr::Int,
            TypeExpr::Float,
            TypeExpr::Bool,
            TypeExpr::List(Box::new(TypeExpr::String)),
            TypeExpr::Map(Box::new(TypeExpr::String)),
            TypeExpr::Struct {
                fields: vec![("a".into(), TypeExpr::String)],
            },
        ] {
            let target = crate::validation::lift_type_expr(&ty).unwrap();
            assert_eq!(
                source.check(
                    target.assignment_sink(&crate::parser::ProviderCustomTypes::default()),
                    UpstreamAssignmentSite::Boundary
                ),
                UpstreamAssignmentCheck::Deferred,
                "{ty}"
            );
        }
    }

    #[test]
    fn issue_4377_advice_keeps_provider_control_text_out_of_diagnostics() {
        let name = format!("Code\x1b[2J{}", "x".repeat(20 * 1024));
        let finding = UpstreamAssignmentFinding::AnnotationRequired {
            source: "up.x".into(),
            expected: name.clone(),
            reason: AnnotationReason::InferredString,
            advice: Box::new(UpstreamAssignmentAdvice::AnnotateExport {
                export: "x".into(),
                annotation: name,
            }),
        };
        let text = finding.to_string();
        assert!(!text.contains('\x1b'));
        assert!(text.contains("truncated,"));
    }
}
