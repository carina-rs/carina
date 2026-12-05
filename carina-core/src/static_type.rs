//! Static-type states carried outside [`crate::parser::TypeExpr`].

use crate::parser::TypeExpr;
use crate::resource::PathSegment;

/// A proven single scalar. Its private constructor is the only place that can
/// create exact inference evidence; collections and unresolved types cannot enter.
///
/// ```compile_fail
/// use carina_core::{parser::TypeExpr, static_type::ScalarType};
/// let _forged = ScalarType(TypeExpr::List(Box::new(TypeExpr::String)));
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct ScalarType(TypeExpr);

impl ScalarType {
    fn is_scalar(ty: &TypeExpr) -> bool {
        use crate::schema::RawShape;
        match ty {
            TypeExpr::String | TypeExpr::Int | TypeExpr::Float | TypeExpr::Bool => true,
            TypeExpr::SchemaType { owned } => match owned.scalar_kind() {
                crate::schema::RefinedScalarKind::String
                | crate::schema::RefinedScalarKind::Int
                | crate::schema::RefinedScalarKind::Float => true,
            },
            TypeExpr::Simple(name) => match name.declaration().raw_shape() {
                RawShape::String { .. }
                | RawShape::Int { .. }
                | RawShape::Float { .. }
                | RawShape::Bool
                | RawShape::Reference { .. } => true,
                RawShape::UnloadedSchemaType(_)
                | RawShape::Duration
                | RawShape::Enum { .. }
                | RawShape::List { .. }
                | RawShape::Map { .. }
                | RawShape::Struct { .. }
                | RawShape::Union(_)
                | RawShape::Ref(_) => false,
            },
            TypeExpr::Duration
            | TypeExpr::UnloadedSchemaType(_)
            | TypeExpr::List(_)
            | TypeExpr::Map(_)
            | TypeExpr::Ref(_)
            | TypeExpr::DottedUnresolved(_)
            | TypeExpr::Struct { .. }
            | TypeExpr::StringLiteral(_)
            | TypeExpr::Union(_) => false,
        }
    }

    fn prove(ty: TypeExpr) -> Result<Self, TypeExpr> {
        if Self::is_scalar(&ty) {
            Ok(Self(ty))
        } else {
            Err(ty)
        }
    }

    fn with_type(mut self, ty: TypeExpr) -> Result<Self, TypeExpr> {
        if Self::is_scalar(&ty) {
            self.0 = ty;
            Ok(self)
        } else {
            Err(ty)
        }
    }

    pub fn type_expr(&self) -> &TypeExpr {
        &self.0
    }
}

/// Main's legacy projection, with consumer checking restricted to proven scalars.
/// Exact construction requires a sealed literal, schema-leaf, declaration or
/// builtin-result source. Mapping cannot promote missing or lossy evidence.
///
/// ```compile_fail
/// use carina_core::{parser::TypeExpr, static_type::SchemaTypeProjection};
/// let _forged = SchemaTypeProjection::Exact(TypeExpr::List(Box::new(TypeExpr::Int)));
/// ```
///
/// ```compile_fail
/// use carina_core::{parser::TypeExpr, static_type::SchemaTypeProjection};
/// let _forged = SchemaTypeProjection::from_type(TypeExpr::String);
/// ```
///
/// ```compile_fail
/// use carina_core::{parser::TypeExpr, static_type::{ExportStaticType, StaticType}};
/// let _forged = ExportStaticType::inferred(StaticType::Known(TypeExpr::String));
/// ```
///
/// ```compile_fail
/// use carina_core::{parser::TypeExpr, static_type::{ConsumerExportStaticType, StaticType}};
/// let _forged = ConsumerExportStaticType::inferred(StaticType::Known(TypeExpr::String));
/// ```
///
/// ```compile_fail
/// use carina_core::{parser::TypeExpr, static_type::SchemaTypeProjection};
/// let _forged = SchemaTypeProjection::derived(TypeExpr::String, []);
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaTypeProjection(Projection);

#[derive(Debug, Clone, PartialEq)]
enum Projection {
    Exact(ScalarType),
    Lossy(TypeExpr),
}

impl SchemaTypeProjection {
    // These four entry points require tokens whose fields are private to their
    // producer modules. No producer can label a bare TypeExpr as exact.
    pub(crate) fn literal(source: crate::parser::retained::exact_sources::literal::Source) -> Self {
        Self::from_faithful_scalar(source.into_type())
    }
    pub(crate) fn schema_leaf(source: crate::validation::inference::schema_leaf::Source) -> Self {
        Self::from_faithful_scalar(source.into_type())
    }
    pub(crate) fn declared(
        source: crate::parser::retained::exact_sources::declared::Source,
    ) -> Self {
        Self::from_declared_type(source.into_type())
    }
    pub(crate) fn builtin_result(source: crate::builtins::exact_result::Source) -> Self {
        Self::from_faithful_scalar(source.into_type())
    }

    fn from_declared_type(ty: TypeExpr) -> Self {
        Self::from_faithful_scalar(ty)
    }

    fn from_faithful_scalar(ty: TypeExpr) -> Self {
        Self(match ScalarType::prove(ty) {
            Ok(scalar) => Projection::Exact(scalar),
            Err(legacy) => Projection::Lossy(legacy),
        })
    }

    fn from_child(child: ScalarType, ty: TypeExpr) -> Self {
        // Consuming existing evidence is mandatory for derivation. Re-proving
        // shape can discard it, but cannot supply a missing faithful source.
        Self(match child.with_type(ty) {
            Ok(child) => Projection::Exact(child),
            Err(legacy) => Projection::Lossy(legacy),
        })
    }

    pub fn lossy(legacy: TypeExpr) -> Self {
        Self(Projection::Lossy(legacy))
    }

    pub fn is_exact_scalar(&self) -> bool {
        match &self.0 {
            Projection::Exact(_) => true,
            Projection::Lossy(_) => false,
        }
    }

    pub fn legacy_type(&self) -> &TypeExpr {
        match &self.0 {
            Projection::Exact(scalar) => scalar.type_expr(),
            Projection::Lossy(legacy) => legacy,
        }
    }

    pub(crate) fn map(self, map: impl FnOnce(TypeExpr) -> TypeExpr) -> Self {
        match self.0 {
            Projection::Exact(scalar) => {
                let ty = map(scalar.0.clone());
                Self::from_child(scalar, ty)
            }
            Projection::Lossy(legacy) => Self::lossy(map(legacy)),
        }
    }

    pub(crate) fn try_map<E>(
        self,
        map: impl FnOnce(TypeExpr) -> Result<TypeExpr, E>,
    ) -> Result<Self, E> {
        match self.0 {
            Projection::Exact(scalar) => {
                let ty = map(scalar.0.clone())?;
                Ok(Self::from_child(scalar, ty))
            }
            Projection::Lossy(legacy) => map(legacy).map(Self::lossy),
        }
    }

    pub(crate) fn and_then(self, map: impl FnOnce(TypeExpr) -> Self) -> Self {
        match self.0 {
            Projection::Exact(scalar) => map(scalar.0),
            Projection::Lossy(legacy) => Self::lossy(map(legacy).into_legacy_value()),
        }
    }

    pub(crate) fn derived<'a>(
        ty: TypeExpr,
        sources: impl IntoIterator<Item = Option<&'a Self>>,
    ) -> Self {
        let mut evidence = None;
        for source in sources {
            match source.map(|source| &source.0) {
                Some(Projection::Exact(scalar)) => {
                    evidence.get_or_insert_with(|| scalar.clone());
                }
                Some(Projection::Lossy(_)) | None => return Self::lossy(ty),
            }
        }
        match evidence {
            Some(child) => Self::from_child(child, ty),
            None => Self::lossy(ty),
        }
    }

    /// Explicitly retain main's projection, including any String placeholders.
    pub fn into_legacy_value(self) -> TypeExpr {
        match self.0 {
            Projection::Exact(scalar) => scalar.0,
            Projection::Lossy(legacy) => legacy,
        }
    }

    fn rewrite(&mut self, rewrite: &mut dyn FnMut(&mut TypeExpr)) {
        let mut legacy = self.legacy_type().clone();
        rewrite(&mut legacy);
        let previous = std::mem::replace(self, Self::lossy(legacy.clone()));
        *self = match previous.0 {
            Projection::Exact(child) => Self::from_child(child, legacy),
            Projection::Lossy(_) => Self::lossy(legacy),
        };
    }

    pub(crate) fn resolve_for_consumer(
        self,
        config: &crate::parser::ProviderContext,
    ) -> ConsumerInferredStaticType {
        match self.0 {
            Projection::Exact(scalar) => {
                match crate::validation::resolve_consumer_static_type(scalar.type_expr(), config) {
                    StaticType::Known(resolved) => {
                        match scalar.with_type(resolved.type_expr().clone()) {
                            Ok(scalar) => StaticType::Known(ConsumerScalarType(scalar)),
                            Err(_legacy) => StaticType::Unchecked(
                                ConsumerInferredUncheckedReason::LossySchemaProjection(
                                    StaticType::Known(resolved),
                                ),
                            ),
                        }
                    }
                    StaticType::Unchecked(reason) => StaticType::Unchecked(
                        ConsumerInferredUncheckedReason::UnnameableInConsumer(reason),
                    ),
                }
            }
            Projection::Lossy(legacy) => {
                StaticType::Unchecked(ConsumerInferredUncheckedReason::LossySchemaProjection(
                    crate::validation::resolve_consumer_static_type(&legacy, config),
                ))
            }
        }
    }
}

/// Consumer resolution of a proven scalar; arbitrary resolved containers cannot
/// be relabeled as checkable inferred exports.
#[derive(Debug, Clone, PartialEq)]
pub struct ConsumerScalarType(ScalarType);
impl ConsumerScalarType {
    pub fn type_expr(&self) -> &TypeExpr {
        self.0.type_expr()
    }
}

/// A checkable export type together with whether it was declared or inferred.
/// Borrowed views and owned diagnostic payloads preserve the same origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CheckableType<T = TypeExpr> {
    Declared(T),
    Inferred(T),
}

impl<T: std::borrow::Borrow<TypeExpr>> CheckableType<T> {
    pub fn type_expr(&self) -> &TypeExpr {
        match self {
            Self::Declared(type_expr) | Self::Inferred(type_expr) => type_expr.borrow(),
        }
    }
}

impl<T> CheckableType<T> {
    pub fn into_type_expr(self) -> T {
        match self {
            Self::Declared(type_expr) | Self::Inferred(type_expr) => type_expr,
        }
    }

    pub(crate) fn map_type_expr<U>(self, map: impl FnOnce(T) -> U) -> CheckableType<U> {
        match self {
            Self::Declared(type_expr) => CheckableType::Declared(map(type_expr)),
            Self::Inferred(type_expr) => CheckableType::Inferred(map(type_expr)),
        }
    }

    pub(crate) fn diagnostic_verb(&self) -> &'static str {
        match self {
            Self::Declared(_type_expr) => "declared",
            Self::Inferred(_type_expr) => "inferred",
        }
    }
}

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

pub type InferredStaticType = StaticType<InferredUncheckedReason, SchemaTypeProjection>;

#[derive(Debug, Clone, PartialEq)]
pub enum ConsumerInferredUncheckedReason {
    InferenceFailed(InferenceError),
    NotInferable(NotInferableReason),
    UnnameableInConsumer(UnnameableInConsumer),
    LossySchemaProjection(ConsumerStaticType),
}

impl From<InferredUncheckedReason> for ConsumerInferredUncheckedReason {
    fn from(reason: InferredUncheckedReason) -> Self {
        match reason {
            InferredUncheckedReason::InferenceFailed(error) => Self::InferenceFailed(error),
            InferredUncheckedReason::NotInferable(reason) => Self::NotInferable(reason),
        }
    }
}

pub type ConsumerInferredStaticType =
    StaticType<ConsumerInferredUncheckedReason, ConsumerScalarType>;

/// The exhaustive answer to whether an export can be checked at a use site.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExportTypeCheck<'a> {
    Checkable(CheckableType<&'a TypeExpr>),
    Unchecked(UncheckedExportType<'a>),
}

/// Why an export has no checkable type. Consumers retain their existing policy
/// for each reason rather than treating all inferred exports as untyped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UncheckedExportType<'a> {
    DeclaredUnchecked(&'a UnnameableInConsumer),
    InferredInferenceFailed(&'a InferenceError),
    InferredNotInferable(&'a NotInferableReason),
    InferredUnnameable(&'a UnnameableInConsumer),
    InferredLossySchemaProjection(&'a ConsumerStaticType),
    InferenceNotRun,
}

#[derive(Debug, Clone, PartialEq)]
enum ExportTypeState<D, I> {
    Declared(D),
    Inferred(I),
}

/// Export inference storage. Source readers use `upstream_type` instead of matching
/// the representation; constructors and consumer resolution preserve origin.
#[derive(Clone, PartialEq)]
pub struct ExportStaticType(ExportTypeState<TypeExpr, InferredStaticType>);

impl std::fmt::Debug for ExportStaticType {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, formatter)
    }
}

/// Source-side export evidence for the upstream's own legacy checks. Inferred
/// types may be lossy; this view is never a consumer checking proof.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExportSourceType<'a> {
    Declared(&'a TypeExpr),
    Inferred(&'a TypeExpr),
    InferenceFailed(&'a InferenceError),
    NotInferable(&'a NotInferableReason),
}

impl<'a> ExportSourceType<'a> {
    pub fn type_expr(self) -> Option<&'a TypeExpr> {
        match self {
            Self::Declared(ty) | Self::Inferred(ty) => Some(ty),
            Self::InferenceFailed(_) | Self::NotInferable(_) => None,
        }
    }
}

impl ExportStaticType {
    pub fn declared(type_expr: TypeExpr) -> Self {
        Self(ExportTypeState::Declared(type_expr))
    }

    /// Known inference must carry its precision; a bare legacy TypeExpr cannot
    /// silently acquire an Exact label here.
    pub(crate) fn inferred(static_type: InferredStaticType) -> Self {
        Self(ExportTypeState::Inferred(static_type))
    }

    pub fn inferred_unchecked(reason: InferredUncheckedReason) -> Self {
        Self::inferred(StaticType::Unchecked(reason))
    }

    /// Retain a legacy type without claiming consumer checking evidence.
    pub fn inferred_legacy(type_expr: TypeExpr) -> Self {
        Self::inferred(StaticType::Known(SchemaTypeProjection::lossy(type_expr)))
    }

    pub(crate) fn inferred_schema_projection(projection: SchemaTypeProjection) -> Self {
        Self::inferred(StaticType::Known(projection))
    }

    /// Preserve main's source projection for upstream-side validation. Consumer
    /// resolution alone decides whether that projection is checkable.
    pub fn upstream_type(&self) -> ExportSourceType<'_> {
        match &self.0 {
            ExportTypeState::Declared(ty) => ExportSourceType::Declared(ty),
            ExportTypeState::Inferred(StaticType::Known(projection)) => {
                ExportSourceType::Inferred(projection.legacy_type())
            }
            ExportTypeState::Inferred(StaticType::Unchecked(
                InferredUncheckedReason::InferenceFailed(error),
            )) => ExportSourceType::InferenceFailed(error),
            ExportTypeState::Inferred(StaticType::Unchecked(
                InferredUncheckedReason::NotInferable(reason),
            )) => ExportSourceType::NotInferable(reason),
        }
    }

    /// Rewrites must re-prove scalar shape before restoring exact evidence.
    pub(crate) fn rewrite_type_expr(&mut self, rewrite: &mut dyn FnMut(&mut TypeExpr)) {
        match &mut self.0 {
            ExportTypeState::Declared(ty) => rewrite(ty),
            ExportTypeState::Inferred(StaticType::Known(projection)) => projection.rewrite(rewrite),
            ExportTypeState::Inferred(StaticType::Unchecked(_reason)) => {}
        }
    }

    /// Transport owned inference results through consumer resolution. This is a
    /// producer adapter; checking readers use the exhaustive borrowed answer.
    pub(crate) fn map_for_consumer(
        self,
        declared: impl FnOnce(TypeExpr) -> ConsumerStaticType,
        inferred: impl FnOnce(InferredStaticType) -> ConsumerInferredStaticType,
    ) -> ConsumerExportStaticType {
        match self.0 {
            ExportTypeState::Declared(type_expr) => {
                ConsumerExportStaticType::declared(declared(type_expr))
            }
            ExportTypeState::Inferred(static_type) => {
                ConsumerExportStaticType::inferred(inferred(static_type))
            }
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct ConsumerExportStaticType(
    ExportTypeState<ConsumerStaticType, ConsumerInferredStaticType>,
);

impl std::fmt::Debug for ConsumerExportStaticType {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, formatter)
    }
}

impl ConsumerExportStaticType {
    pub fn declared(static_type: ConsumerStaticType) -> Self {
        Self(ExportTypeState::Declared(static_type))
    }

    pub(crate) fn inferred(static_type: ConsumerInferredStaticType) -> Self {
        Self(ExportTypeState::Inferred(static_type))
    }

    pub fn inferred_unchecked(reason: ConsumerInferredUncheckedReason) -> Self {
        Self::inferred(StaticType::Unchecked(reason))
    }

    /// Declarations provide faithful source evidence; inferred scalars can only
    /// carry their existing proof into a new judgement.
    pub(crate) fn reference_projection(&self) -> Option<SchemaTypeProjection> {
        match &self.0 {
            ExportTypeState::Declared(StaticType::Known(resolved)) => Some(
                SchemaTypeProjection::from_declared_type(resolved.type_expr().clone()),
            ),
            ExportTypeState::Inferred(StaticType::Known(resolved)) => {
                Some(SchemaTypeProjection(Projection::Exact(resolved.0.clone())))
            }
            ExportTypeState::Declared(StaticType::Unchecked(_))
            | ExportTypeState::Inferred(StaticType::Unchecked(_)) => None,
        }
    }

    /// Main's resolved source contract for checking persisted upstream values.
    /// Lossy inferred projections still constrain STATE values at plan/apply.
    pub fn state_value_type(&self) -> Option<&TypeExpr> {
        match &self.0 {
            ExportTypeState::Declared(ty) => ty.known(),
            ExportTypeState::Inferred(StaticType::Known(scalar)) => Some(scalar.type_expr()),
            ExportTypeState::Inferred(StaticType::Unchecked(
                ConsumerInferredUncheckedReason::LossySchemaProjection(legacy),
            )) => legacy.known(),
            ExportTypeState::Inferred(StaticType::Unchecked(
                ConsumerInferredUncheckedReason::InferenceFailed(_)
                | ConsumerInferredUncheckedReason::NotInferable(_)
                | ConsumerInferredUncheckedReason::UnnameableInConsumer(_),
            )) => None,
        }
    }

    /// Return a consumer-resolved type or the precise reason it is unchecked.
    pub fn checkable_type(&self) -> ExportTypeCheck<'_> {
        match &self.0 {
            ExportTypeState::Declared(StaticType::Known(resolved)) => {
                ExportTypeCheck::Checkable(CheckableType::Declared(resolved.type_expr()))
            }
            ExportTypeState::Inferred(StaticType::Known(resolved)) => {
                ExportTypeCheck::Checkable(CheckableType::Inferred(resolved.type_expr()))
            }
            ExportTypeState::Declared(StaticType::Unchecked(reason)) => {
                ExportTypeCheck::Unchecked(UncheckedExportType::DeclaredUnchecked(reason))
            }
            ExportTypeState::Inferred(StaticType::Unchecked(
                ConsumerInferredUncheckedReason::InferenceFailed(error),
            )) => ExportTypeCheck::Unchecked(UncheckedExportType::InferredInferenceFailed(error)),
            ExportTypeState::Inferred(StaticType::Unchecked(
                ConsumerInferredUncheckedReason::NotInferable(reason),
            )) => ExportTypeCheck::Unchecked(UncheckedExportType::InferredNotInferable(reason)),
            ExportTypeState::Inferred(StaticType::Unchecked(
                ConsumerInferredUncheckedReason::UnnameableInConsumer(reason),
            )) => ExportTypeCheck::Unchecked(UncheckedExportType::InferredUnnameable(reason)),
            ExportTypeState::Inferred(StaticType::Unchecked(
                ConsumerInferredUncheckedReason::LossySchemaProjection(projection),
            )) => ExportTypeCheck::Unchecked(UncheckedExportType::InferredLossySchemaProjection(
                projection,
            )),
        }
    }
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

// Test fixtures construct an explicit declaration, never an unclassified type.
#[cfg(test)]
pub(crate) fn declared_projection_for_test(type_expr: TypeExpr) -> SchemaTypeProjection {
    crate::parser::retained::exact_sources::declared::argument(&crate::parser::ArgumentParameter::<
        TypeExpr,
    > {
        name: "fixture".into(),
        static_type: type_expr,
        default: None,
        description: None,
        validations: Vec::new(),
    })
}

#[cfg(test)]
mod export_type_check_tests {
    use super::*;
    use crate::parser::ProviderContext;

    #[test]
    fn source_debug_and_consumer_trust_distinguish_exact_and_lossy() {
        let exact = ExportStaticType::inferred(StaticType::Known(declared_projection_for_test(
            TypeExpr::Int,
        )));
        let lossy = ExportStaticType::inferred(StaticType::Known(SchemaTypeProjection::lossy(
            TypeExpr::Int,
        )));
        assert_ne!(exact, lossy);
        assert_eq!(
            format!("{exact:?}"),
            "Inferred(Known(SchemaTypeProjection(Exact(ScalarType(Int)))))"
        );
        assert_eq!(
            format!("{lossy:?}"),
            "Inferred(Known(SchemaTypeProjection(Lossy(Int))))"
        );
        assert_eq!(exact.upstream_type(), lossy.upstream_type());
        let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let exact = crate::validation::resolve_export_static_type_for_consumer(exact, &context);
        let lossy = crate::validation::resolve_export_static_type_for_consumer(lossy, &context);
        assert_eq!(
            exact.checkable_type(),
            ExportTypeCheck::Checkable(CheckableType::Inferred(&TypeExpr::Int))
        );
        assert!(matches!(
            lossy.checkable_type(),
            ExportTypeCheck::Unchecked(UncheckedExportType::InferredLossySchemaProjection(_))
        ));
    }

    #[test]
    fn only_single_scalars_can_acquire_exact_inference_evidence() {
        for ty in [
            TypeExpr::String,
            TypeExpr::Int,
            TypeExpr::Float,
            TypeExpr::Bool,
            TypeExpr::Simple(crate::parser::BuiltinTypeName::lookup("ipv4_cidr").unwrap()),
        ] {
            let projected = declared_projection_for_test(ty.clone());
            assert!(projected.is_exact_scalar(), "{projected:?}");
            assert_eq!(projected.legacy_type(), &ty);
        }
        for ty in [
            TypeExpr::Duration,
            TypeExpr::List(Box::new(TypeExpr::Int)),
            TypeExpr::Map(Box::new(TypeExpr::String)),
            TypeExpr::Struct {
                fields: vec![("field".into(), TypeExpr::Bool)],
            },
            TypeExpr::StringLiteral("value".into()),
            TypeExpr::Union(vec![TypeExpr::Int, TypeExpr::String]),
            TypeExpr::Ref(crate::parser::ResourceTypePath::new(
                "mock",
                "test.resource",
            )),
            TypeExpr::DottedUnresolved(crate::parser::ResourceTypePath::new("mock", "Unknown")),
        ] {
            let projected = declared_projection_for_test(ty.clone());
            assert!(!projected.is_exact_scalar(), "{projected:?}");
            assert_eq!(projected.into_legacy_value(), ty);
        }
    }

    #[test]
    fn derived_types_cannot_promote_lossy_or_container_projections() {
        for source in [
            SchemaTypeProjection::lossy(TypeExpr::String),
            declared_projection_for_test(TypeExpr::List(Box::new(TypeExpr::Int))),
        ] {
            assert!(!source.clone().map(|_| TypeExpr::Int).is_exact_scalar());
            assert!(
                !source
                    .clone()
                    .try_map::<()>(|_| Ok(TypeExpr::Int))
                    .unwrap()
                    .is_exact_scalar()
            );
            assert!(
                !source
                    .and_then(|_| declared_projection_for_test(TypeExpr::Int))
                    .is_exact_scalar()
            );
        }
        let scalar = declared_projection_for_test(TypeExpr::Int);
        assert!(
            !scalar
                .map(|ty| TypeExpr::List(Box::new(ty)))
                .is_exact_scalar()
        );
    }

    #[test]
    fn rewrites_reprove_scalar_shape_and_preserve_prior_lossiness() {
        for mut projected in [
            declared_projection_for_test(TypeExpr::Int),
            SchemaTypeProjection::lossy(TypeExpr::Int),
        ] {
            projected.rewrite(&mut |ty| *ty = TypeExpr::List(Box::new(TypeExpr::Int)));
            assert!(!projected.is_exact_scalar());
            projected.rewrite(&mut |ty| *ty = TypeExpr::String);
            assert!(!projected.is_exact_scalar());
        }
    }

    #[test]
    fn derivation_requires_every_source_and_at_least_one_exact_child() {
        let exact = declared_projection_for_test(TypeExpr::Int);
        let lossy = SchemaTypeProjection::lossy(TypeExpr::Int);
        for sources in [
            vec![],
            vec![None],
            vec![Some(&exact), None],
            vec![Some(&exact), Some(&lossy)],
        ] {
            let projected = SchemaTypeProjection::derived(TypeExpr::Int, sources);
            assert!(!projected.is_exact_scalar(), "{projected:?}");
            assert_eq!(projected.legacy_type(), &TypeExpr::Int);
        }
        assert!(SchemaTypeProjection::derived(TypeExpr::Int, [Some(&exact)]).is_exact_scalar());
    }

    #[test]
    fn narrowing_bare_struct_fields_cannot_create_exact_evidence() {
        let projected = crate::validation::narrow_type_expr(
            &TypeExpr::Struct {
                fields: vec![("field".into(), TypeExpr::String)],
            },
            &[crate::resource::PathSegment::Field {
                name: "field".into(),
            }],
            None,
        )
        .unwrap();
        assert_eq!(projected.legacy_type(), &TypeExpr::String);
        assert!(!projected.is_exact_scalar());
    }

    #[test]
    fn public_legacy_constructor_keeps_scalar_state_contract_without_consumer_evidence() {
        let context = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let source = ExportStaticType::inferred_legacy(TypeExpr::String);
        assert_eq!(
            source.upstream_type(),
            ExportSourceType::Inferred(&TypeExpr::String)
        );
        let consumer = crate::validation::resolve_export_static_type_for_consumer(source, &context);
        assert!(matches!(
            consumer.checkable_type(),
            ExportTypeCheck::Unchecked(UncheckedExportType::InferredLossySchemaProjection(_))
        ));
        assert_eq!(consumer.state_value_type(), Some(&TypeExpr::String));
    }

    #[test]
    fn declared_and_inferred_exports_share_the_checkable_answer() {
        for (source, expected) in [
            (
                ExportStaticType::declared(TypeExpr::Int),
                ExportSourceType::Declared(&TypeExpr::Int),
            ),
            (
                ExportStaticType::inferred(StaticType::Known(
                    crate::static_type::declared_projection_for_test(TypeExpr::Int),
                )),
                ExportSourceType::Inferred(&TypeExpr::Int),
            ),
        ] {
            assert_eq!(source.upstream_type(), expected);
        }
        for (source, expected) in [
            (
                ConsumerExportStaticType::declared(StaticType::Known(ConsumerResolvedType::new(
                    TypeExpr::Int,
                ))),
                CheckableType::Declared(&TypeExpr::Int),
            ),
            (
                ConsumerExportStaticType::inferred(
                    crate::static_type::declared_projection_for_test(TypeExpr::Int)
                        .resolve_for_consumer(&ProviderContext::new(
                            crate::EnvironmentSnapshot::empty(),
                        )),
                ),
                CheckableType::Inferred(&TypeExpr::Int),
            ),
        ] {
            assert_eq!(
                source.checkable_type(),
                ExportTypeCheck::Checkable(expected)
            );
        }
    }

    #[test]
    fn unchecked_export_answers_preserve_their_reasons() {
        let error = InferenceError::UnknownType {
            reason: "dynamic".into(),
        };
        let reason = NotInferableReason::MissingValue;
        for (source, expected) in [
            (
                ExportStaticType::inferred(StaticType::Unchecked(
                    InferredUncheckedReason::InferenceFailed(error.clone()),
                )),
                ExportSourceType::InferenceFailed(&error),
            ),
            (
                ExportStaticType::inferred(StaticType::Unchecked(
                    InferredUncheckedReason::NotInferable(reason.clone()),
                )),
                ExportSourceType::NotInferable(&reason),
            ),
        ] {
            assert_eq!(source.upstream_type(), expected);
        }
        let original =
            TypeExpr::DottedUnresolved(crate::parser::ResourceTypePath::new("missing", "Type"));
        let unnameable = match crate::validation::resolve_consumer_static_type(
            &original,
            &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        ) {
            StaticType::Known(_type_expr) => panic!("missing provider type must be unchecked"),
            StaticType::Unchecked(reason) => reason,
        };
        for (source, expected) in [
            (
                ConsumerExportStaticType::declared(StaticType::Unchecked(unnameable.clone())),
                UncheckedExportType::DeclaredUnchecked(&unnameable),
            ),
            (
                ConsumerExportStaticType::inferred(StaticType::Unchecked(
                    ConsumerInferredUncheckedReason::InferenceFailed(error.clone()),
                )),
                UncheckedExportType::InferredInferenceFailed(&error),
            ),
            (
                ConsumerExportStaticType::inferred(StaticType::Unchecked(
                    ConsumerInferredUncheckedReason::NotInferable(reason.clone()),
                )),
                UncheckedExportType::InferredNotInferable(&reason),
            ),
            (
                ConsumerExportStaticType::inferred(StaticType::Unchecked(
                    ConsumerInferredUncheckedReason::UnnameableInConsumer(unnameable.clone()),
                )),
                UncheckedExportType::InferredUnnameable(&unnameable),
            ),
        ] {
            assert_eq!(
                source.checkable_type(),
                ExportTypeCheck::Unchecked(expected)
            );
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
