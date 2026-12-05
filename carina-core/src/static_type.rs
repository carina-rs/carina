//! Static-type states carried outside [`crate::parser::TypeExpr`].

use crate::parser::TypeExpr;
use crate::resource::PathSegment;

#[derive(Debug, Clone, PartialEq)]
pub enum StaticType<R, K = TypeExpr> {
    Known(K),
    Unchecked(R),
}

impl<R> StaticType<R> {
    pub fn known(&self) -> Option<&TypeExpr> {
        match self {
            Self::Known(type_expr) => Some(type_expr),
            Self::Unchecked(_reason) => None,
        }
    }
}

/// A type expression that successfully passed consumer-side resolution.
///
/// The private field prevents parser-phase [`TypeExpr`] values from being
/// relabeled as consumer-resolved by downstream crates. Consumer resolution
/// returns this proof as the `Known` payload of [`ConsumerStaticType`].
///
/// ```compile_fail
/// use carina_core::parser::TypeExpr;
/// use carina_core::static_type::{ConsumerResolvedType, ConsumerStaticType, StaticType};
///
/// let _forged: ConsumerStaticType =
///     StaticType::Known(ConsumerResolvedType(TypeExpr::String));
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ConsumerResolvedType(TypeExpr);

impl ConsumerResolvedType {
    pub(crate) fn new(type_expr: TypeExpr) -> Self {
        Self(type_expr)
    }

    pub fn type_expr(&self) -> &TypeExpr {
        &self.0
    }
}

impl<R> StaticType<R, ConsumerResolvedType> {
    pub fn known(&self) -> Option<&TypeExpr> {
        match self {
            Self::Known(resolved) => Some(resolved.type_expr()),
            Self::Unchecked(_reason) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, thiserror::Error)]
pub enum StaticTypeResolutionError {
    #[error("unknown custom type '{name}'", name = crate::provider_text::DiagnosticText::new(name))]
    UnknownCustomType { name: String },
    #[error("unknown custom type '{name}'; suggestion: use '{suggestion}'", name = crate::provider_text::DiagnosticText::new(name), suggestion = crate::provider_text::DiagnosticText::new(suggestion))]
    UnknownCustomTypeWithSuggestion { name: String, suggestion: String },
    #[error("custom type '{name}' has conflicting scalar kinds: {first_kind} and {second_kind}", name = crate::provider_text::DiagnosticText::new(name))]
    ConflictingScalarKinds {
        name: String,
        first_kind: crate::schema::RefinedScalarKind,
        second_kind: crate::schema::RefinedScalarKind,
    },
    #[error("cannot resolve declaration of custom type '{name}': {reason}", name = crate::provider_text::DiagnosticText::new(name), reason = crate::provider_text::DiagnosticText::new(reason))]
    MissingDeclaration { name: String, reason: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnnameableInConsumer {
    original: TypeExpr,
    resolution_error: StaticTypeResolutionError,
}

impl UnnameableInConsumer {
    pub(crate) fn new(original: TypeExpr, resolution_error: StaticTypeResolutionError) -> Self {
        Self {
            original,
            resolution_error,
        }
    }

    pub fn original(&self) -> &TypeExpr {
        &self.original
    }

    pub fn resolution_error(&self) -> &StaticTypeResolutionError {
        &self.resolution_error
    }
}

/// Parser/local declarations carry [`TypeExpr`] directly; only consumer
/// resolution outputs can carry [`ConsumerStaticType`] and its unchecked state.
///
/// ```compile_fail
/// use carina_core::parser::TypeExpr;
/// use carina_core::static_type::{
///     ConsumerStaticType, StaticType, StaticTypeResolutionError, UnnameableInConsumer,
/// };
///
/// let _forged: ConsumerStaticType = StaticType::Unchecked(UnnameableInConsumer {
///     original: TypeExpr::String,
///     resolution_error: StaticTypeResolutionError::UnknownCustomType {
///         name: "forged".to_string(),
///     },
/// });
/// ```
pub type ConsumerStaticType = StaticType<UnnameableInConsumer, ConsumerResolvedType>;

/// User-facing label for a declared type. An unchecked consumer boundary is
/// still displayed with its authored declaration; unchecked controls type
/// enforcement, not whether the declaration remains visible.
pub fn consumer_static_type_label(static_type: &ConsumerStaticType) -> &TypeExpr {
    match static_type {
        StaticType::Known(resolved) => resolved.type_expr(),
        StaticType::Unchecked(reason) => reason.original(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotInferableReason {
    /// A valid expression whose type requires its resolved value.
    #[error("{reason}", reason = crate::provider_text::DiagnosticText::new(reason))]
    ValueDependent { reason: String },
    #[error("missing value")]
    MissingValue,
    #[error("binding `{binding}` is not inferable in this context", binding = crate::provider_text::DiagnosticText::new(binding))]
    NonInferableBinding { binding: String },
    #[error("schema is unavailable for binding `{binding}`", binding = crate::provider_text::DiagnosticText::new(binding))]
    SchemaUnavailable { binding: String },
    #[error("provider schema is unavailable for type `{identity}`", identity = crate::provider_text::DiagnosticText::new(identity.to_string()))]
    CustomTypeSchemaUnavailable {
        identity: crate::schema::TypeIdentity,
    },
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum InferenceError {
    #[error(transparent)]
    UpstreamAssignment(Box<crate::validation::upstream_assignment::UpstreamAssignmentFinding>),
    #[error("{}", crate::resource::INSIDE_SECRET_MESSAGE)]
    InsideSecret {},
    #[error("Type mismatch: {types} (from {})", crate::schema::SECRET_VALUE_MASK)]
    SecretAssignmentMismatch {
        types: crate::schema::MismatchTypeNames,
    },
    #[error(transparent)]
    MissingEvidence(#[from] crate::parser::retained::MissingEvidence),
    #[error("{reason}", reason = crate::provider_text::DiagnosticText::new(reason))]
    UnknownType { reason: String },
    #[error(transparent)]
    SchemaResolution {
        error: Box<crate::schema::TypeError>,
    },
    #[error(transparent)]
    TypeResolution { error: StaticTypeResolutionError },
    #[error("collection element types disagree: `{}` vs `{}`", crate::provider_text::DiagnosticText::new(types.expected()), crate::provider_text::DiagnosticText::new(types.actual()))]
    HeterogeneousCollection {
        types: crate::schema::MismatchTypeNames,
    },
    #[error("coalesce default type `{}` does not match left type `{}`", crate::provider_text::DiagnosticText::new(types.actual()), crate::provider_text::DiagnosticText::new(types.expected()))]
    IncompatibleCoalesceTypes {
        types: crate::schema::MismatchTypeNames,
    },
    #[error("operator '{op}': {side} operand must be Int, got {actual}", actual = crate::provider_text::DiagnosticText::new(actual))]
    InvalidIntegerArithmeticOperand {
        op: crate::integer_arithmetic::IntegerOp,
        side: crate::integer_arithmetic::IntegerOperandSide,
        actual: String,
        operator_span: crate::integer_arithmetic::IntegerOperatorSpan,
    },
    #[error(transparent)]
    FunctionBodyLoopScope(Box<crate::parser::retained::FunctionBodyLoopScopeFinding>),
    #[error("unknown binding `{binding}`", binding = crate::provider_text::DiagnosticText::new(binding))]
    UnknownBinding { binding: String },
    #[error("unknown attribute `{attribute}` on `{binding}`", binding = crate::provider_text::DiagnosticText::new(binding), attribute = crate::provider_text::DiagnosticText::new(attribute))]
    UnknownAttribute { binding: String, attribute: String },
    #[error("cannot apply access {step} to {base_type}", base_type = crate::provider_text::DiagnosticText::new(base_type), step = crate::provider_text::DiagnosticText::new(step.to_string()))]
    InvalidAccess {
        base_type: String,
        step: PathSegment,
    },
    #[error("cyclic composition binding chain: {}", crate::provider_text::DiagnosticText::new(cycle.join(" -> ")))]
    CyclicVirtualBinding { cycle: Vec<String> },
}

/// Keep public type context and remove names, paths and value payloads.
impl crate::resource::InsideSecret for InferenceError {
    fn inside_secret(self) -> Self {
        match self {
            Self::UpstreamAssignment(finding) => Self::UpstreamAssignment(finding.inside_secret()),
            error @ (Self::InsideSecret {}
            | Self::SecretAssignmentMismatch { .. }
            | Self::HeterogeneousCollection { .. }
            | Self::IncompatibleCoalesceTypes { .. }
            | Self::InvalidIntegerArithmeticOperand { .. }) => error,
            _ => Self::InsideSecret {},
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum InferenceIssue {
    #[error(transparent)]
    Failed(InferenceError),
    #[error(transparent)]
    NotInferable(NotInferableReason),
}

impl From<InferenceError> for InferenceIssue {
    fn from(error: InferenceError) -> Self {
        Self::Failed(error)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum InferredUncheckedReason {
    NoProjection,
    ProhibitedSecret,
    InferenceFailed(InferenceError),
    NotInferable(NotInferableReason),
}

impl From<InferenceIssue> for InferredUncheckedReason {
    fn from(issue: InferenceIssue) -> Self {
        match issue {
            InferenceIssue::Failed(error) => Self::InferenceFailed(error),
            InferenceIssue::NotInferable(reason) => Self::NotInferable(reason),
        }
    }
}

pub type InferredStaticType = StaticType<InferredUncheckedReason>;

#[derive(Debug, Clone, PartialEq)]
pub enum ConsumerInferredUncheckedReason {
    NoProjection,
    ProhibitedSecret,
    InferenceFailed(InferenceError),
    NotInferable(NotInferableReason),
    UnnameableInConsumer(UnnameableInConsumer),
}

impl From<InferredUncheckedReason> for ConsumerInferredUncheckedReason {
    fn from(reason: InferredUncheckedReason) -> Self {
        match reason {
            InferredUncheckedReason::NoProjection => Self::NoProjection,
            InferredUncheckedReason::ProhibitedSecret => Self::ProhibitedSecret,
            InferredUncheckedReason::InferenceFailed(error) => Self::InferenceFailed(error),
            InferredUncheckedReason::NotInferable(reason) => Self::NotInferable(reason),
        }
    }
}

pub type ConsumerInferredStaticType =
    StaticType<ConsumerInferredUncheckedReason, ConsumerResolvedType>;

#[derive(Debug, Clone, PartialEq)]
pub enum ExportStaticType {
    Declared(TypeExpr),
    Inferred(InferredStaticType),
}

impl ExportStaticType {
    pub fn known(&self) -> Option<&TypeExpr> {
        match self {
            Self::Declared(type_expr) => Some(type_expr),
            Self::Inferred(static_type) => static_type.known(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConsumerExportStaticType {
    Declared(ConsumerStaticType),
    Inferred(ConsumerInferredStaticType),
}

impl crate::resource::InsideSecret for InferenceIssue {
    fn inside_secret(self) -> Self {
        match self {
            Self::Failed(error) => {
                Self::Failed(crate::resource::InsideSecret::inside_secret(error))
            }
            Self::NotInferable(_) => Self::Failed(InferenceError::InsideSecret {}),
        }
    }
}

/// Source-only facts retained without reading an upstream provider installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamExportDescription {
    pub(crate) shape: UpstreamExportShape,
    pub(crate) attribute_provider: Option<String>,
    pub(crate) unavailable_provider: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpstreamExportShape {
    Unavailable,
    String,
    Int,
    Float,
    Bool,
    Duration,
    List(Vec<Self>),
    Map(Vec<(String, Self)>),
}
impl UpstreamExportDescription {
    pub(crate) fn unavailable() -> Self {
        Self {
            shape: UpstreamExportShape::Unavailable,
            attribute_provider: None,
            unavailable_provider: None,
        }
    }
}

/// The complete consumer read contract for an upstream export.
#[derive(Debug, Clone, Copy)]
pub enum UpstreamExportRead<'a> {
    Declared {
        ty: &'a ConsumerResolvedType,
    },
    Inferred {
        ty: &'a ConsumerResolvedType,
        origin: &'a UpstreamValueOrigin,
    },
    ValueDependent {
        reason: &'a str,
        description: &'a UpstreamExportDescription,
    },
    Unchecked {
        reason: UpstreamUncheckedReason<'a>,
        description: &'a UpstreamExportDescription,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportTypeOrigin {
    Declared,
    Inferred,
}

#[derive(Debug, Clone, Copy)]
pub enum UpstreamUncheckedReason<'a> {
    NonInferableBinding {
        binding: &'a str,
    },
    SchemaUnavailable {
        binding: &'a str,
    },
    CustomTypeSchemaUnavailable {
        identity: &'a crate::schema::TypeIdentity,
    },
    UnnameableInConsumer {
        origin: ExportTypeOrigin,
        reason: &'a UnnameableInConsumer,
    },
    InferenceFailed(&'a InferenceError),
    MissingValue,
    InferenceNotRun,
    NoProjection,
    ProhibitedSecret,
}

/// Expression provenance survives aliases and collection selection.
#[derive(Debug, Clone, PartialEq)]
pub enum UpstreamValueOrigin {
    Constructed,
    ConstructedString(String),
    ForwardedAttribute,
    List(Vec<Self>),
    Map(std::collections::BTreeMap<String, Self>),
    Unavailable,
}
impl UpstreamValueOrigin {
    pub(crate) fn selected(&self, segments: &[PathSegment]) -> &Self {
        let Some((head, tail)) = segments.split_first() else {
            return self;
        };
        match (self, head) {
            (
                Self::List(items),
                PathSegment::Subscript {
                    index: crate::resource::Subscript::Int { index },
                },
            ) => items
                .get(*index as usize)
                .map_or(self, |item| item.selected(tail)),
            (Self::Map(items), PathSegment::Field { name }) => {
                items.get(name).map_or(self, |item| item.selected(tail))
            }
            (
                Self::Map(items),
                PathSegment::Subscript {
                    index: crate::resource::Subscript::Str { key },
                },
            ) => items
                .get(key.expose_plaintext())
                .map_or(self, |item| item.selected(tail)),
            (
                Self::Constructed
                | Self::ConstructedString(_)
                | Self::ForwardedAttribute
                | Self::Unavailable,
                PathSegment::Field { .. } | PathSegment::Subscript { .. },
            )
            | (
                Self::List(_),
                PathSegment::Field { .. }
                | PathSegment::Subscript {
                    index: crate::resource::Subscript::Str { .. },
                },
            )
            | (
                Self::Map(_),
                PathSegment::Subscript {
                    index: crate::resource::Subscript::Int { .. },
                },
            ) => self,
        }
    }
}

impl std::fmt::Display for UpstreamUncheckedReason<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonInferableBinding { binding } => {
                write!(f, "binding `{binding}` is not inferable in this context")
            }
            Self::SchemaUnavailable { binding } => {
                write!(f, "schema is unavailable for binding `{binding}`")
            }
            Self::CustomTypeSchemaUnavailable { identity } => {
                write!(f, "provider schema is unavailable for type `{identity}`")
            }
            Self::UnnameableInConsumer { reason, origin: _ } => reason.resolution_error().fmt(f),
            Self::InferenceFailed(error) => error.fmt(f),
            Self::MissingValue => f.write_str("missing value"),
            Self::InferenceNotRun => f.write_str("export inference has not run"),
            Self::NoProjection => {
                f.write_str("type unavailable for a conversion-carrying metadata query")
            }
            Self::ProhibitedSecret => f.write_str("secret exports are prohibited"),
        }
    }
}

impl std::fmt::Display for ExportTypeOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Declared => f.write_str("declared"),
            Self::Inferred => f.write_str("inferred"),
        }
    }
}

#[cfg(test)]
mod provider_text_tests {
    use super::*;

    #[test]
    fn r18_resolution_adapters_preserve_cause_text_in_display_only_renderers() {
        let cause = StaticTypeResolutionError::UnknownCustomTypeWithSuggestion {
            name: "mock.Nope".into(),
            suggestion: "mock.Name".into(),
        };
        let expected = "unknown custom type 'mock.Nope'; suggestion: use 'mock.Name'";
        let inference = InferenceError::TypeResolution { error: cause };
        assert_eq!(inference.to_string(), expected);
        let deferred =
            crate::validation::DeferredAccessTypeError::InvalidAccess { error: inference };
        assert_eq!(deferred.to_string(), expected);
    }

    #[test]
    fn r18_resolution_schema_adapter_preserves_cause_text_in_display_only_renderers() {
        let cause = crate::schema::value_validation::resolve_assignment_declaration(
            &crate::schema::CompiledAttributeType::ref_("absent"),
            &Default::default(),
        )
        .unwrap_err();
        let expected = cause.to_string();
        let inference = InferenceError::SchemaResolution {
            error: Box::new(cause),
        };
        assert_eq!(inference.to_string(), expected);
        let deferred =
            crate::validation::DeferredAccessTypeError::InvalidAccess { error: inference };
        assert_eq!(deferred.to_string(), expected);
    }

    #[test]
    fn provider_text_inference_and_resolution_errors_keep_raw_metadata() {
        let raw = format!("Type\x1b[2J\u{9b}{}", "x".repeat(20 * 1024));
        let error = StaticTypeResolutionError::UnknownCustomType { name: raw.clone() };
        assert!(!error.to_string().contains(['\x1b', '\u{9b}']));
        assert!(error.to_string().contains("truncated,"));
        assert!(
            matches!(error, StaticTypeResolutionError::UnknownCustomType { name } if name == raw)
        );
        let error = InferenceError::InvalidIntegerArithmeticOperand {
            op: crate::integer_arithmetic::IntegerOp::Add,
            side: crate::integer_arithmetic::IntegerOperandSide::Left,
            actual: raw.clone(),
            operator_span: crate::integer_arithmetic::IntegerOperatorSpan::synthetic(),
        };
        assert!(!error.to_string().contains(['\x1b', '\u{9b}']));
        let error = NotInferableReason::CustomTypeSchemaUnavailable {
            identity: crate::schema::TypeIdentity::bare(raw),
        };
        assert!(!error.to_string().contains(['\x1b', '\u{9b}']));
    }
}

#[cfg(test)]
mod upstream_read_tests {
    use super::*;
    use crate::upstream_exports::UpstreamExportType;

    #[test]
    fn issue_4377_read_contract_preserves_every_unchecked_reason() {
        let failure = InferenceError::UnknownBinding {
            binding: "missing".into(),
        };
        let unnameable = UnnameableInConsumer::new(
            TypeExpr::DottedUnresolved(crate::parser::ResourceTypePath::new("other", "Id")),
            StaticTypeResolutionError::UnknownCustomType {
                name: "other.Id".into(),
            },
        );
        let inferred = |reason| {
            UpstreamExportType::from_static(ConsumerExportStaticType::Inferred(
                StaticType::Unchecked(reason),
            ))
        };
        let cases = [
            (
                inferred(ConsumerInferredUncheckedReason::NotInferable(
                    NotInferableReason::NonInferableBinding {
                        binding: "base".into(),
                    },
                )),
                "binding",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::NotInferable(
                    NotInferableReason::SchemaUnavailable {
                        binding: "r".into(),
                    },
                )),
                "schema",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::NotInferable(
                    NotInferableReason::CustomTypeSchemaUnavailable {
                        identity: crate::schema::TypeIdentity::bare("Id"),
                    },
                )),
                "custom schema",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::NotInferable(
                    NotInferableReason::MissingValue,
                )),
                "missing",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::NotInferable(
                    NotInferableReason::ValueDependent {
                        reason: "value needed".into(),
                    },
                )),
                "value",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::InferenceFailed(failure)),
                "failed",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::NoProjection),
                "projection",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::ProhibitedSecret),
                "secret",
            ),
            (
                inferred(ConsumerInferredUncheckedReason::UnnameableInConsumer(
                    unnameable.clone(),
                )),
                "inferred unavailable",
            ),
            (
                UpstreamExportType::from_static(ConsumerExportStaticType::Declared(
                    StaticType::Unchecked(unnameable),
                )),
                "declared unavailable",
            ),
            (UpstreamExportType::inference_not_run(), "bootstrap"),
            (
                UpstreamExportType::from_static(ConsumerExportStaticType::Declared(
                    StaticType::Known(ConsumerResolvedType::new(TypeExpr::Int)),
                )),
                "declared",
            ),
            (
                UpstreamExportType::from_static(ConsumerExportStaticType::Inferred(
                    StaticType::Known(ConsumerResolvedType::new(TypeExpr::Int)),
                )),
                "inferred",
            ),
        ];
        for (export, expected) in cases {
            let actual = match export.read_type() {
                UpstreamExportRead::Declared { ty } => {
                    assert_eq!(ty.type_expr(), &TypeExpr::Int);
                    "declared"
                }
                UpstreamExportRead::Inferred { ty, origin: _ } => {
                    assert_eq!(ty.type_expr(), &TypeExpr::Int);
                    "inferred"
                }
                UpstreamExportRead::ValueDependent {
                    reason,
                    description: _,
                } => {
                    assert_eq!(reason, "value needed");
                    "value"
                }
                UpstreamExportRead::Unchecked {
                    reason,
                    description: _,
                } => match reason {
                    UpstreamUncheckedReason::NonInferableBinding { binding } => {
                        assert_eq!(binding, "base");
                        "binding"
                    }
                    UpstreamUncheckedReason::SchemaUnavailable { binding } => {
                        assert_eq!(binding, "r");
                        "schema"
                    }
                    UpstreamUncheckedReason::CustomTypeSchemaUnavailable { identity } => {
                        assert_eq!(identity.kind, "Id");
                        "custom schema"
                    }
                    UpstreamUncheckedReason::UnnameableInConsumer {
                        origin: ExportTypeOrigin::Declared,
                        reason: _,
                    } => "declared unavailable",
                    UpstreamUncheckedReason::UnnameableInConsumer {
                        origin: ExportTypeOrigin::Inferred,
                        reason: _,
                    } => "inferred unavailable",
                    UpstreamUncheckedReason::InferenceFailed(error) => {
                        assert!(matches!(error, InferenceError::UnknownBinding { .. }));
                        "failed"
                    }
                    UpstreamUncheckedReason::MissingValue => "missing",
                    UpstreamUncheckedReason::InferenceNotRun => "bootstrap",
                    UpstreamUncheckedReason::NoProjection => "projection",
                    UpstreamUncheckedReason::ProhibitedSecret => "secret",
                },
            };
            assert_eq!(actual, expected);
        }
    }
}
