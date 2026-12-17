//! Value-versus-`TypeExpr` checking shared by expansion, validation, and diagnostics.

use std::fmt;

use crate::ValueDescription;
use crate::parser::retained::{JudgedExpr, MissingEvidence, OrdinaryJudgedExpr, SinkRejection};
use crate::parser::{
    LoadedProviderContext, ProviderContext, TypeExpr, validate_builtin_custom_type,
    validate_schema_custom_type_with_context,
};
use crate::resource::{BindingAddress, ConcreteValue, DeferredValue, PlaceholderKind, Value};

// This mode is private to the checker. Only a KnownValue can
// enter the resolved branch; authored APIs always require JudgedExpr.
#[derive(Clone, Copy)]
enum ValueCheckEvidence<'a> {
    Authored(OrdinaryJudgedExpr<'a>),
    Resolved,
    UpstreamExport,
}

impl<'a> ValueCheckEvidence<'a> {
    fn step(
        self,
        f: impl FnOnce(OrdinaryJudgedExpr<'a>) -> Result<OrdinaryJudgedExpr<'a>, MissingEvidence>,
    ) -> Result<Self, MissingEvidence> {
        match self {
            Self::Authored(expression) => f(expression).map(Self::Authored),
            Self::Resolved | Self::UpstreamExport => Ok(self),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum FunctionExpressionError {
    #[error(transparent)]
    Annotation(#[from] crate::static_type::InferenceIssue),
    #[error(transparent)]
    Expression(#[from] crate::static_type::InferenceError),
}

pub(crate) fn admit_function_expression(
    expression: &JudgedExpr,
    expected: &TypeExpr,
    types: super::inference::JudgementTypeContext<'_>,
) -> Result<crate::parser::retained::ExpressionAdmission, SinkRejection<FunctionExpressionError>> {
    let config = types.provider_context();
    let sink = types
        .function_annotation(expected)
        .map_err(|error| SinkRejection::Ordinary(FunctionExpressionError::Annotation(error)))?;
    crate::parser::retained::admit_with_context(
        expression,
        &sink,
        crate::parser::retained::AdmissionContext::Function,
        config,
    )
    .map_err(|error| error.map_ordinary(Into::into))
    .map(|admission| match admission {
        crate::parser::retained::ExpressionAdmission::ValueCheck
        | crate::parser::retained::ExpressionAdmission::UnprovenValueCheck => {
            crate::parser::retained::ExpressionAdmission::ValueCheck
        }
        crate::parser::retained::ExpressionAdmission::DeferredInterpolation
        | crate::parser::retained::ExpressionAdmission::UnprovenInterpolation => {
            crate::parser::retained::ExpressionAdmission::DeferredInterpolation
        }
        pending @ crate::parser::retained::ExpressionAdmission::ProviderPending(_) => pending,
    })
}

#[derive(Clone, Copy)]
pub(crate) enum FunctionTypePosition<'a> {
    Parameter(&'a str),
    Return,
}

impl fmt::Display for FunctionTypePosition<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parameter(name) => write!(f, "parameter '{name}'"),
            Self::Return => f.write_str("return value"),
        }
    }
}

/// Advice can name only a type with a DSL annotation spelling.
pub(crate) struct WritableType(String);

impl WritableType {
    pub(crate) fn schema(
        ty: crate::schema::TypeInSchema<'_, crate::schema::Compiled>,
    ) -> Option<Self> {
        ty.writable_type_name().map(Self)
    }

    pub(crate) fn expression(ty: &TypeExpr) -> Self {
        Self(ty.to_string())
    }

    pub(crate) fn reference(ty: &crate::binding_index::ResolvedRefType) -> Option<Self> {
        ty.constraints().next()?.writable_type_name().map(Self)
    }
}

pub(crate) enum FunctionTypeSource<'a> {
    Typed {
        display: String,
        writable: Option<WritableType>,
    },
    Unknown,
    UntypedExport(&'a str),
    UntypedParameter {
        function: &'a str,
        parameter: &'a str,
    },
}

/// Only type/source metadata reaches this formatter, never an argument value.
pub(crate) fn format_function_type_promise_error(
    function: &str,
    position: FunctionTypePosition<'_>,
    declared: &TypeExpr,
    source: FunctionTypeSource<'_>,
) -> String {
    let (subject, repair) = match position {
        FunctionTypePosition::Parameter(_) => ("its argument", "the parameter"),
        FunctionTypePosition::Return => ("its value", "the return type"),
    };
    let evidence = match (&source, position) {
        (FunctionTypeSource::Unknown, FunctionTypePosition::Parameter(_)) => {
            "its argument has no known type".into()
        }
        (FunctionTypeSource::Unknown, FunctionTypePosition::Return) => {
            "the body has no known type".into()
        }
        (FunctionTypeSource::Typed { display: ty, .. }, FunctionTypePosition::Parameter(_)) => {
            format!("its argument has type {ty}")
        }
        (FunctionTypeSource::Typed { display: ty, .. }, FunctionTypePosition::Return) => {
            format!("the body's type is {ty}")
        }
        (FunctionTypeSource::UntypedExport(export), _) => {
            format!("{subject} comes from upstream export '{export}', which has no declared type")
        }
        (FunctionTypeSource::UntypedParameter { parameter, .. }, FunctionTypePosition::Return) => {
            format!("it comes from parameter '{parameter}', which has no declared type")
        }
        (
            FunctionTypeSource::UntypedParameter {
                function,
                parameter,
            },
            FunctionTypePosition::Parameter(_),
        ) => {
            format!(
                "its argument comes from parameter '{parameter}' of function '{function}', which has no declared type"
            )
        }
    };
    let unknown_advice = match position {
        FunctionTypePosition::Parameter(_) => {
            "Pass a value known at validate, or give the argument a type that proves it fits."
        }
        FunctionTypePosition::Return => {
            "Pass a value known at validate, or give the return value a type that proves it fits."
        }
    };
    let advice = match source {
        FunctionTypeSource::Unknown => unknown_advice.into(),
        FunctionTypeSource::UntypedExport(_) => {
            "Pass a value known at validate, or declare the export's type.".into()
        }
        FunctionTypeSource::UntypedParameter { parameter, .. } => format!(
            "Pass a value known at validate, or declare the type of parameter '{parameter}'."
        ),
        // A named reference can retain a value check even for its own type.
        FunctionTypeSource::Typed { writable: None, .. } => unknown_advice.into(),
        FunctionTypeSource::Typed {
            writable: Some(WritableType(ty)),
            ..
        } if ty == declared.to_string() => unknown_advice.into(),
        FunctionTypeSource::Typed {
            writable: Some(WritableType(ty)),
            ..
        } => format!(
            "Pass a value known at validate, or declare {repair} as {ty} and let the resource attribute that receives it check the value."
        ),
    };
    format!(
        "function '{function}': {position} is declared as {declared}, but {evidence}, so validate cannot prove it fits. {advice}"
    )
}

#[derive(Debug)]
pub(crate) enum BoundaryValueCheck {
    Accepted,
    ExistingError(TypeExprValueError),
    Unproven(UnprovenBoundaryType),
}

/// Only the declared-boundary judgement can mint this missing proof.
#[derive(Debug)]
pub(crate) struct UnprovenBoundaryType {
    declared: TypeExpr,
    source: TypeExpr,
}

pub(crate) enum BoundaryTypePosition<'a> {
    ModuleArgument { call: &'a str, argument: &'a str },
    Attribute(&'a str),
}

impl UnprovenBoundaryType {
    pub(crate) fn message(self, position: BoundaryTypePosition<'_>) -> String {
        let (position, repair) = match position {
            BoundaryTypePosition::ModuleArgument { call, argument } => (
                format!("module call '{call}': argument '{argument}'"),
                "argument",
            ),
            BoundaryTypePosition::Attribute(name) => (format!("attribute '{name}'"), "attribute"),
        };
        let Self { declared, source } = self;
        format!(
            "{position} is declared as {declared}, but its value has type {source}, so validate cannot prove it fits. Pass a value known at validate, or declare the {repair} as {source} and let the resource attribute that receives it check the value."
        )
    }
}

/// Widen exactly the String refinements covered by the two admission
/// allowances, retaining every container, field and other declared leaf.
fn widen_boundary_allowances(declared: &TypeExpr) -> TypeExpr {
    match declared {
        TypeExpr::Simple(_) | TypeExpr::SchemaType { .. } if declared.is_string_shaped() => {
            TypeExpr::String
        }
        TypeExpr::List(inner) => TypeExpr::List(Box::new(widen_boundary_allowances(inner))),
        TypeExpr::Map(inner) => TypeExpr::Map(Box::new(widen_boundary_allowances(inner))),
        TypeExpr::Struct { fields } => TypeExpr::Struct {
            fields: fields
                .iter()
                .map(|(name, ty)| (name.clone(), widen_boundary_allowances(ty)))
                .collect(),
        },
        TypeExpr::Union(members)
            if !members.is_empty()
                && members
                    .iter()
                    .all(|member| matches!(member, TypeExpr::StringLiteral(_))) =>
        {
            TypeExpr::String
        }
        TypeExpr::Union(members) => {
            let mut widened = Vec::new();
            for member in members.iter().map(widen_boundary_allowances) {
                if !widened.contains(&member) {
                    widened.push(member);
                }
            }
            if widened.len() == 1 {
                widened.remove(0)
            } else {
                TypeExpr::Union(widened)
            }
        }
        TypeExpr::String
        | TypeExpr::Bool
        | TypeExpr::Int
        | TypeExpr::Float
        | TypeExpr::Duration
        | TypeExpr::Simple(_)
        | TypeExpr::SchemaType { .. }
        | TypeExpr::UnloadedSchemaType(_)
        | TypeExpr::Ref(_)
        | TypeExpr::DottedUnresolved(_)
        | TypeExpr::StringLiteral(_) => declared.clone(),
    }
}

/// Provider authority available to internal value-checking pipelines.
///
/// Construction is crate-private: loaded paths retain the opaque production
/// witness. Incomplete catalogs defer unavailable owners while retaining
/// strict validation for owners whose schemas loaded successfully.
#[derive(Clone, Copy)]
pub(crate) enum TypecheckProviderContext<'a> {
    Loaded(&'a LoadedProviderContext),
    Session(&'a dyn crate::validation::deferred_types::ProviderTypeCheckContext),
    LoadedParserCatalog(&'a ProviderContext),
    Providerless(&'a ProviderContext),
}

impl<'a> TypecheckProviderContext<'a> {
    pub(crate) fn for_session(
        session: &'a dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Self {
        Self::Session(session)
    }

    pub(crate) fn session(
        self,
    ) -> Option<&'a dyn crate::validation::deferred_types::ProviderTypeCheckContext> {
        match self {
            Self::Session(session) => Some(session),
            _ => None,
        }
    }

    pub(crate) fn loaded(config: &'a LoadedProviderContext) -> Self {
        Self::Loaded(config)
    }

    pub(crate) fn providerless(config: &'a ProviderContext) -> Self {
        Self::Providerless(config)
    }

    /// The parser borrows the raw context inside its lexical scopes. Classify
    /// that authority once, before checking a parameter or return value.
    pub(crate) fn for_parser(config: &'a ProviderContext) -> Self {
        if config.custom_types_loaded() {
            Self::LoadedParserCatalog(config)
        } else {
            Self::Providerless(config)
        }
    }

    pub(crate) fn as_provider_context(self) -> &'a ProviderContext {
        match self {
            Self::Loaded(config) => config.as_provider_context(),
            Self::Session(session) => session.catalog(),
            Self::LoadedParserCatalog(config) | Self::Providerless(config) => config,
        }
    }

    pub(crate) fn loaded_context(self) -> Option<&'a LoadedProviderContext> {
        match self {
            Self::Loaded(config) => Some(config),
            Self::Session(session) => session.loaded_context(),
            Self::LoadedParserCatalog(_) | Self::Providerless(_) => None,
        }
    }

    pub(crate) fn check<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &Value<P, B>,
        inference: OrdinaryJudgedExpr<'_>,
    ) -> Result<(), TypeExprValueError> {
        let check = check_type_expr_value_inner(expected, value, self, inference);
        if let Self::Session(session) = self
            && !session.catalog().custom_types_loaded()
        {
            return check.record_deferred(session);
        }
        check.require_provider_schemas()
    }

    pub(crate) fn check_at<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &Value<P, B>,
        inference: OrdinaryJudgedExpr<'_>,
        site: super::deferred_types::ProviderTypeCheckSite,
    ) -> Result<(), TypeExprValueError> {
        let check = check_type_expr_value_inner(expected, value, self, inference);
        if self.requires_provider_schemas() {
            check.require_provider_schemas()
        } else {
            match self.session() {
                Some(session) => check.record_at(session, site),
                None => check.require_provider_schemas(),
            }
        }
    }

    /// Walk evaluated collection members, keeping unknown constructions opaque.
    /// Reuse validation's value projection and knowledge rather than operands.
    fn has_known_part_at_validate<P: PlaceholderKind, B: BindingAddress>(
        value: &Value<P, B>,
        config: &ProviderContext,
    ) -> bool {
        use crate::resolver::ValueResolution;
        use crate::resource::knowledge::KnowledgeContext;

        let projected;
        let value = if matches!(value, Value::Deferred(_)) {
            projected = match crate::resolver::project_ref_value_status(
                value,
                &crate::binding_index::ResolvedBindings::default(),
                config,
            ) {
                Ok(ValueResolution::Present(value) | ValueResolution::Unknown(value)) => value,
                _ => return false,
            };
            &projected
        } else {
            value
        };
        match value {
            Value::Concrete(ConcreteValue::List(items)) => {
                items.is_empty()
                    || items
                        .iter()
                        .any(|value| Self::has_known_part_at_validate(value, config))
            }
            Value::Concrete(ConcreteValue::Map(fields)) => {
                fields.is_empty()
                    || fields
                        .values()
                        .any(|value| Self::has_known_part_at_validate(value, config))
            }
            Value::Concrete(ConcreteValue::StringList(_)) => true,
            _ => value
                .knowledge(&KnowledgeContext::validation())
                .is_ok_and(|proof| proof.into_classification().into_known().is_ok()),
        }
    }

    /// The module boundary pairs this value-constraint pass with BindingIndex
    /// reference validation. Missing proof rejects only wholly unknown values.
    pub(crate) fn check_boundary_values_at<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &Value<P, B>,
        expression: OrdinaryJudgedExpr<'_>,
        site: super::deferred_types::ProviderTypeCheckSite,
    ) -> BoundaryValueCheck {
        let config = self.as_provider_context();
        let source = expression.for_sink(expected, config);
        let admission = crate::parser::retained::admit_ordinary_with_context(
            source.source(),
            expected,
            crate::parser::retained::AdmissionContext::Boundary,
            config,
        );
        let check = check_protected_value(expected, value, |value| {
            check_admitted_type_expr_value(
                expected,
                value,
                config,
                &source,
                admission.clone(),
                if self.requires_provider_schemas() {
                    ProviderCustomTypeValidation::Loaded
                } else {
                    ProviderCustomTypeValidation::Providerless
                },
            )
        });
        let deferred = matches!(check, TypeExprValueCheck::Deferred(_));
        let existing = match self.session() {
            Some(session) if !self.requires_provider_schemas() => check.record_at(session, site),
            _ => check.require_provider_schemas(),
        };
        if let Err(error) = existing {
            return BoundaryValueCheck::ExistingError(error);
        }
        if deferred || Self::has_known_part_at_validate(value, config) {
            return BoundaryValueCheck::Accepted;
        }
        match admission {
            Ok(
                crate::parser::retained::ExpressionAdmission::UnprovenValueCheck
                | crate::parser::retained::ExpressionAdmission::UnprovenInterpolation,
            ) => {}
            Ok(
                crate::parser::retained::ExpressionAdmission::ValueCheck
                | crate::parser::retained::ExpressionAdmission::DeferredInterpolation
                | crate::parser::retained::ExpressionAdmission::ProviderPending(_),
            )
            | Err(_) => return BoundaryValueCheck::Accepted,
        }
        // Admission alone owns the missing proof. Diagnostic spelling must
        // never turn a missing display type into acceptance.
        let declared =
            super::resolve_type_expr(expected, config).unwrap_or_else(|_| expected.clone());
        let source = widen_boundary_allowances(&declared);
        BoundaryValueCheck::Unproven(UnprovenBoundaryType { declared, source })
    }

    pub(crate) fn check_resolved_constraints<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &crate::resource::knowledge::KnownValue<'_, P, B>,
    ) -> TypeExprValueCheck<'a> {
        self.check_known_constraints(expected, value, ValueCheckEvidence::Resolved)
    }

    /// Check known collection members without treating pending members as values.
    /// The caller retains the remaining runtime check for the whole argument.
    pub(crate) fn check_known_parts<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &crate::resource::knowledge::Classification<'_, P, B>,
    ) -> TypeExprValueCheck<'a> {
        use crate::resource::knowledge::{Classification, ShapeView};
        match value {
            Classification::Known(value) => self.check_resolved_constraints(expected, value),
            Classification::ShapeKnown(shape) => shape.visit(
                |shape| match (expected, shape) {
                    (TypeExpr::List(inner), ShapeView::List(items)) => {
                        TypeExprValueCheck::all(items.iter().enumerate().map(|(index, item)| {
                            self.check_known_parts(inner, item)
                                .prepend(TypeExprValuePathSegment::ListIndex(index))
                        }))
                    }
                    (TypeExpr::Map(inner), ShapeView::Map(entries)) => {
                        TypeExprValueCheck::all(entries.iter().map(|(key, item)| {
                            self.check_known_parts(inner, item)
                                .prepend(TypeExprValuePathSegment::MapKey((*key).into()))
                        }))
                    }
                    (TypeExpr::Struct { fields }, ShapeView::Map(entries)) => {
                        TypeExprValueCheck::all(fields.iter().filter_map(|(name, ty)| {
                            entries.get(name.as_str()).map(|item| {
                                self.check_known_parts(ty, item)
                                    .prepend(TypeExprValuePathSegment::StructField(name.clone()))
                            })
                        }))
                    }
                    _ => TypeExprValueCheck::Assignable,
                },
                |_| TypeExprValueCheck::Assignable,
            ),
            Classification::Pending(_) | Classification::Failed(_) => {
                TypeExprValueCheck::Assignable
            }
        }
    }

    /// Persisted enum tags establish identity, but do not prove membership in
    /// the downstream's currently installed schema declaration.
    pub(crate) fn check_upstream_export_constraints<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &crate::resource::knowledge::KnownValue<'_, P, B>,
    ) -> TypeExprValueCheck<'a> {
        self.check_known_constraints(expected, value, ValueCheckEvidence::UpstreamExport)
    }

    fn check_known_constraints<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &crate::resource::knowledge::KnownValue<'_, P, B>,
        evidence: ValueCheckEvidence<'_>,
    ) -> TypeExprValueCheck<'a> {
        let resolved_value = value.to_value();
        check_type_expr_value_inner_with_mode(
            expected,
            &resolved_value,
            self.as_provider_context(),
            evidence,
            if self.requires_provider_schemas() {
                ProviderCustomTypeValidation::Loaded
            } else {
                ProviderCustomTypeValidation::Providerless
            },
        )
    }

    pub(crate) fn check_resolved_constraints_at<P: PlaceholderKind, B: BindingAddress>(
        self,
        expected: &TypeExpr,
        value: &crate::resource::knowledge::KnownValue<'_, P, B>,
        site: super::deferred_types::ProviderTypeCheckSite,
    ) -> Result<(), TypeExprValueError> {
        let check = self.check_resolved_constraints(expected, value);
        match self.session() {
            Some(session) if !self.requires_provider_schemas() => check.record_at(session, site),
            _ => check.require_provider_schemas(),
        }
    }

    pub(crate) fn requires_provider_schemas(self) -> bool {
        self.as_provider_context().custom_types_loaded()
    }
}

/// The outcome of checking a value. Missing provider evidence is preserved
/// recursively until a caller chooses the policy for its validation phase.
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub enum TypeExprValueCheck<'s> {
    Assignable,
    Mismatch(TypeExprValueError),
    Deferred(TypeExprValueDeferral<'s>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeExprValueDeferral<'s> {
    pub path: Vec<TypeExprValuePathSegment>,
    pub expected: Box<TypeExpr>,
    pub actual: Box<ValueDescription>,
    pub reason: crate::parser::CustomTypeValidationError,
    provider_types: Vec<TypeExpr>,
    additional: Vec<TypeExprValueDeferral<'s>>,
    brand: std::marker::PhantomData<fn(&'s ()) -> &'s ()>,
}

impl TypeExprValueDeferral<'_> {
    fn merge(mut self, other: Self) -> Self {
        self.additional.push(other);
        self
    }

    fn into_checks(mut self) -> Vec<Self> {
        let additional = std::mem::take(&mut self.additional);
        let mut checks = vec![self];
        for check in additional {
            checks.extend(check.into_checks());
        }
        checks
    }

    fn prepend(&mut self, segment: TypeExprValuePathSegment) {
        self.path.insert(0, segment.clone());
        for check in &mut self.additional {
            check.prepend(segment.clone());
        }
    }
}

impl<'s> TypeExprValueCheck<'s> {
    /// Intermediate bootstrap/editor checks may retain unavailable evidence.
    /// A terminal providerless pipeline must settle its sites through
    /// [`super::deferred_types::TypeCheckSession`].
    pub fn record_deferred(
        self,
        sink: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
    ) -> Result<(), TypeExprValueError> {
        match self {
            Self::Assignable => Ok(()),
            Self::Deferred(deferred) => {
                for check in deferred.into_checks() {
                    for expected in check.provider_types {
                        sink.record_type(&expected, &format!("value check ({})", check.reason));
                    }
                }
                Ok(())
            }
            Self::Mismatch(error) => Err(error),
        }
    }

    pub fn record_at(
        self,
        sink: &dyn crate::validation::deferred_types::ProviderTypeCheckContext,
        site: super::deferred_types::ProviderTypeCheckSite,
    ) -> Result<(), TypeExprValueError> {
        match self {
            Self::Assignable => Ok(()),
            Self::Deferred(deferred) => {
                for check in deferred.into_checks() {
                    for expected in check.provider_types {
                        sink.record(&expected, site.clone());
                    }
                }
                Ok(())
            }
            Self::Mismatch(error) => Err(error),
        }
    }

    /// Loaded validation must have provider evidence for custom-type checks.
    pub fn require_provider_schemas(self) -> Result<(), TypeExprValueError> {
        match self {
            Self::Assignable => Ok(()),
            Self::Mismatch(error) => Err(error),
            Self::Deferred(deferred) => Err(TypeExprValueError::CustomTypeValidation {
                path: deferred.path,
                expected: deferred.expected,
                actual: deferred.actual,
                error: Box::new(deferred.reason),
            }),
        }
    }

    fn from_result(result: Result<(), TypeExprValueError>) -> Self {
        match result {
            Ok(()) => Self::Assignable,
            Err(error) => Self::Mismatch(error),
        }
    }

    fn prepend(self, segment: TypeExprValuePathSegment) -> Self {
        match self {
            Self::Assignable => Self::Assignable,
            Self::Mismatch(error) => Self::Mismatch(error.prepend(segment)),
            Self::Deferred(mut deferred) => {
                deferred.prepend(segment);
                Self::Deferred(deferred)
            }
        }
    }

    fn all(checks: impl IntoIterator<Item = Self>) -> Self {
        let mut result = Self::Assignable;
        for check in checks {
            match check {
                Self::Mismatch(_) => return check,
                Self::Deferred(evidence) => {
                    result = Self::Deferred(match result {
                        Self::Deferred(previous) => previous.merge(evidence),
                        Self::Assignable | Self::Mismatch(_) => evidence,
                    })
                }
                Self::Assignable => {}
            }
        }
        result
    }

    fn any(checks: impl IntoIterator<Item = Self>, mismatch: TypeExprValueError) -> Self {
        let mut result = Self::Mismatch(mismatch);
        for check in checks {
            match check {
                Self::Assignable => return Self::Assignable,
                Self::Deferred(evidence) => {
                    result = Self::Deferred(match result {
                        Self::Deferred(previous) => previous.merge(evidence),
                        Self::Assignable | Self::Mismatch(_) => evidence,
                    })
                }
                Self::Mismatch(TypeExprValueError::InvalidAccess {
                    error: crate::static_type::InferenceError::MissingEvidence(_),
                }) => return check,
                Self::Mismatch(_) => {}
            }
        }
        result
    }
}

/// One step from the checked value's root to the mismatched leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeExprValuePathSegment {
    ListIndex(usize),
    MapKey(String),
    StructField(String),
}

/// A typed value mismatch against a declared [`TypeExpr`].
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExprValueError {
    InferredTypeMismatch {
        path: Vec<TypeExprValuePathSegment>,
        types: crate::schema::MismatchTypeNames,
    },
    Mismatch {
        path: Vec<TypeExprValuePathSegment>,
        expected: Box<TypeExpr>,
        actual: Box<ValueDescription>,
        validator_message: Option<Box<str>>,
        hint: Option<&'static str>,
    },
    MissingStructField {
        path: Vec<TypeExprValuePathSegment>,
        field: String,
        expected: Box<TypeExpr>,
    },
    UnknownStructField {
        path: Vec<TypeExprValuePathSegment>,
        expected: Box<TypeExpr>,
        actual: Box<ValueDescription>,
        field: String,
    },
    InvalidAccess {
        error: crate::static_type::InferenceError,
    },
    CustomTypeValidation {
        path: Vec<TypeExprValuePathSegment>,
        expected: Box<TypeExpr>,
        actual: Box<ValueDescription>,
        error: Box<crate::parser::CustomTypeValidationError>,
    },
}

impl TypeExprValueError {
    pub(crate) fn inferred_reference_location(
        &self,
    ) -> Option<&crate::parser::DeclarationLocation> {
        match self {
            Self::InvalidAccess { error } => error.inferred_reference_location(),
            _ => None,
        }
    }

    pub(crate) fn at_assignment(&self, label: &str) -> Self {
        match self {
            Self::InvalidAccess { error } => Self::InvalidAccess {
                error: error.clone().at_assignment(label),
            },
            other => other.clone(),
        }
    }
    /// Upstream values are not authored in the consumer directory. Keep the
    /// checker-produced path/type/kind, discarding value-bearing validator text.
    pub(crate) fn into_upstream_diagnostic(self) -> Self {
        match self {
            Self::Mismatch {
                path,
                expected,
                actual,
                ..
            }
            | Self::CustomTypeValidation {
                path,
                expected,
                actual,
                ..
            } => Self::Mismatch {
                path,
                expected,
                actual: Box::new(actual.kind_only()),
                validator_message: None,
                hint: None,
            },
            Self::UnknownStructField {
                mut path,
                expected,
                actual,
                field,
            } => {
                path.push(TypeExprValuePathSegment::StructField(field));
                Self::Mismatch {
                    path,
                    expected,
                    actual: Box::new(actual.kind_only()),
                    validator_message: None,
                    hint: Some("field is not declared in this struct"),
                }
            }
            Self::MissingStructField {
                mut path,
                field,
                expected,
            } => {
                path.push(TypeExprValuePathSegment::StructField(field));
                Self::Mismatch {
                    path,
                    expected,
                    actual: Box::new(ValueDescription::missing()),
                    validator_message: None,
                    hint: None,
                }
            }
            other => other,
        }
    }

    fn prepend(mut self, segment: TypeExprValuePathSegment) -> Self {
        match &mut self {
            Self::InferredTypeMismatch { path, .. }
            | Self::Mismatch { path, .. }
            | Self::MissingStructField { path, .. }
            | Self::UnknownStructField { path, .. }
            | Self::CustomTypeValidation { path, .. } => path.insert(0, segment),
            Self::InvalidAccess { .. } => {}
        }
        self
    }
}

// Display is the complete legacy diagnostic, including any nested cause.
impl std::error::Error for TypeExprValueError {}

fn write_path(f: &mut fmt::Formatter<'_>, path: &[TypeExprValuePathSegment]) -> fmt::Result {
    if path.is_empty() {
        return Ok(());
    }
    f.write_str("at ")?;
    for (index, segment) in path.iter().enumerate() {
        if index > 0 {
            f.write_str(" -> ")?;
        }
        match segment {
            TypeExprValuePathSegment::ListIndex(index) => write!(f, "list element {index}")?,
            TypeExprValuePathSegment::MapKey(key) => write!(f, "map key '{key}'")?,
            TypeExprValuePathSegment::StructField(field) => write!(f, "struct field '{field}'")?,
        }
    }
    f.write_str(": ")
}

impl fmt::Display for TypeExprValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InferredTypeMismatch { path, types } => {
                write_path(f, path)?;
                types.fmt(f)
            }
            Self::Mismatch {
                path,
                expected,
                actual,
                validator_message,
                hint,
            } => {
                write_path(f, path)?;
                write!(f, "expected {expected}, got {actual}")?;
                if let Some(message) = validator_message {
                    write!(f, ": {message}")?;
                }
                if let Some(hint) = hint {
                    write!(f, ". {hint}")?;
                }
                Ok(())
            }
            Self::MissingStructField { path, field, .. } => {
                write_path(f, path)?;
                write!(f, "expected struct, missing field '{field}'.")
            }
            Self::UnknownStructField { path, field, .. } => {
                write_path(f, path)?;
                write!(f, "expected struct, unknown field '{field}'.")
            }
            Self::InvalidAccess { error } => error.fmt(f),
            Self::CustomTypeValidation {
                path,
                expected,
                actual,
                error,
            } => {
                write_path(f, path)?;
                write!(f, "expected {expected}, got {actual}: {error}")?;
                if matches!(
                    error.as_ref(),
                    crate::parser::CustomTypeValidationError::ProvidersNotLoaded
                ) {
                    f.write_str("; value validation requires an owner-qualified schema type")?;
                }
                Ok(())
            }
        }
    }
}

/// Check a value against a declared type with loaded provider custom types.
///
/// Unresolved values defer until the binding/reference validation or
/// evaluation phase that has their types.
///
/// Authored checks require evidence produced from the complete expression.
/// There is no provisional variant that an authored caller can select.
///
/// ```compile_fail,E0603
/// use carina_core::validation::typecheck::ValueCheckEvidence;
/// let bypass = ValueCheckEvidence::Resolved;
/// ```
pub fn check_type_expr_value<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    config: &'s LoadedProviderContext,
    inference: OrdinaryJudgedExpr<'_>,
) -> TypeExprValueCheck<'s> {
    check_type_expr_value_inner_with_mode(
        expected,
        value,
        config.as_provider_context(),
        ValueCheckEvidence::Authored(inference),
        ProviderCustomTypeValidation::Loaded,
    )
}

/// Check a value without loaded providers.
///
/// Structural checks and provider-independent leaves run normally. A
/// provider-owned custom-type leaf defers when its owner is unavailable.
/// Partial catalogs still invoke the resolver for successfully loaded owners.
pub fn check_type_expr_value_providerless<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    config: &'s ProviderContext,
    inference: OrdinaryJudgedExpr<'_>,
) -> TypeExprValueCheck<'s> {
    check_type_expr_value_inner_with_mode(
        expected,
        value,
        config,
        ValueCheckEvidence::Authored(inference),
        ProviderCustomTypeValidation::Providerless,
    )
}

#[derive(Clone, Copy)]
enum ProviderCustomTypeValidation {
    Loaded,
    Providerless,
}

fn check_type_expr_value_inner<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    config: TypecheckProviderContext<'s>,
    inference: OrdinaryJudgedExpr<'_>,
) -> TypeExprValueCheck<'s> {
    check_type_expr_value_inner_with_mode(
        expected,
        value,
        config.as_provider_context(),
        ValueCheckEvidence::Authored(inference),
        if config.requires_provider_schemas() {
            ProviderCustomTypeValidation::Loaded
        } else {
            ProviderCustomTypeValidation::Providerless
        },
    )
}

fn deferred_provider_check<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
) -> TypeExprValueCheck<'s> {
    TypeExprValueCheck::Deferred(TypeExprValueDeferral {
        path: Vec::new(),
        expected: Box::new(expected.clone()),
        actual: Box::new(ValueDescription::of(value)),
        reason: crate::parser::CustomTypeValidationError::ProvidersNotLoaded,
        provider_types: vec![expected.clone()],
        additional: Vec::new(),
        brand: std::marker::PhantomData,
    })
}

fn check_protected_value<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    check: impl FnOnce(&Value<P, B>) -> TypeExprValueCheck<'s>,
) -> TypeExprValueCheck<'s> {
    use TypeExprValueCheck::{Assignable, Mismatch};
    let Value::Deferred(DeferredValue::Secret(inner)) = value else {
        return check(value);
    };
    let content = match inner.value() {
        Ok(content) => content,
        // No provider return declaration or value exists yet.
        Err(crate::parser::ProviderFunctionsNotSupported) => {
            return deferred_provider_check(expected, value);
        }
    };
    let checked = content.try_project_plaintext(|value| {
        match check_protected_value(expected, value, check) {
            Mismatch(_) => Err(()),
            checked => Ok(checked),
        }
    });
    match checked {
        Err(()) => Mismatch(mismatch(expected, value)),
        Ok(TypeExprValueCheck::Deferred(mut deferred)) => {
            fn protect<P: PlaceholderKind, B: BindingAddress>(
                deferred: &mut TypeExprValueDeferral<'_>,
                secret: &Value<P, B>,
            ) {
                deferred.path.clear();
                *deferred.actual = ValueDescription::of(secret);
                for child in &mut deferred.additional {
                    protect(child, secret);
                }
            }
            protect(&mut deferred, value);
            TypeExprValueCheck::Deferred(deferred)
        }
        Ok(Assignable) => Assignable,
        Ok(Mismatch(_)) => unreachable!("mismatches cross the protected error channel"),
    }
}

fn check_type_expr_value_inner_with_mode<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    config: &'s ProviderContext,
    inference: ValueCheckEvidence<'_>,
    provider_custom_types: ProviderCustomTypeValidation,
) -> TypeExprValueCheck<'s> {
    check_protected_value(expected, value, |value| {
        let ValueCheckEvidence::Authored(expression) = inference else {
            return check_constraint_value(
                expected,
                value,
                config,
                inference,
                provider_custom_types,
            );
        };
        let expression = expression.for_sink(expected, config);
        let admission = crate::parser::retained::admit_ordinary_with_context(
            expression.source(),
            expected,
            crate::parser::retained::AdmissionContext::Assignment,
            config,
        );
        check_admitted_type_expr_value(
            expected,
            value,
            config,
            &expression,
            admission,
            provider_custom_types,
        )
    })
}

fn check_admitted_type_expr_value<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    config: &'s ProviderContext,
    expression: &crate::parser::retained::OrdinarySinkJudgedExpr<'_>,
    admission: Result<
        crate::parser::retained::ExpressionAdmission,
        crate::static_type::InferenceError,
    >,
    provider_custom_types: ProviderCustomTypeValidation,
) -> TypeExprValueCheck<'s> {
    use TypeExprValueCheck::{Assignable, Mismatch};
    let inference = ValueCheckEvidence::Authored(expression.source());
    match admission {
        Err(error) => {
            // Concrete recursion may supply a more precise field/index diagnostic,
            // but it can never turn a rejected admission into success or deferral.
            let retains_children = matches!(
                value,
                Value::Deferred(DeferredValue::ModuleIf(_) | DeferredValue::Coalesce { .. })
                    | Value::Concrete(ConcreteValue::List(_) | ConcreteValue::Map(_))
            );
            if matches!(
                error,
                crate::static_type::InferenceError::MissingEvidence(_)
                    | crate::static_type::InferenceError::InferredUpstreamKind { .. }
            ) || (!retains_children
                && matches!(
                    error,
                    crate::static_type::InferenceError::HeterogeneousCollection { .. }
                ))
            {
                return Mismatch(TypeExprValueError::InvalidAccess { error });
            }
            if retains_children {
                let diagnostic = check_constraint_value(
                    expected,
                    value,
                    config,
                    inference,
                    provider_custom_types,
                );
                if matches!(diagnostic, Mismatch(_)) {
                    return diagnostic;
                }
            }
            match expression.static_type() {
                Ok(actual)
                    if !value
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                        .is_ok_and(|value| value.into_known().is_ok())
                        && matches!(
                            inferred_type_assignment(expected, actual, &config.custom_types),
                            crate::schema::TypeAssignability::Mismatch
                        ) =>
                {
                    inferred_value_check(expected, actual, value, config)
                }
                _ => Mismatch(mismatch(expected, value)),
            }
        }
        Ok(admission) => {
            let interpolation = match &admission {
                crate::parser::retained::ExpressionAdmission::DeferredInterpolation
                | crate::parser::retained::ExpressionAdmission::UnprovenInterpolation => true,
                crate::parser::retained::ExpressionAdmission::ValueCheck
                | crate::parser::retained::ExpressionAdmission::UnprovenValueCheck
                | crate::parser::retained::ExpressionAdmission::ProviderPending(_) => false,
            };
            if matches!(
                expression.static_type(),
                Err(crate::static_type::InferenceIssue::NotInferable(
                    crate::static_type::NotInferableReason::CustomTypeSchemaUnavailable { .. }
                ))
            ) {
                return deferred_provider_check(expected, value);
            }
            if !value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .is_ok_and(|value| value.into_known().is_ok())
                && (expression.requires_declared_assignment()
                    || (expression.is_single_string_construction() && interpolation))
            {
                return match admission {
                    crate::parser::retained::ExpressionAdmission::ProviderPending(_) => {
                        deferred_provider_check(expected, value)
                    }
                    crate::parser::retained::ExpressionAdmission::ValueCheck
                    | crate::parser::retained::ExpressionAdmission::DeferredInterpolation
                    | crate::parser::retained::ExpressionAdmission::UnprovenValueCheck
                    | crate::parser::retained::ExpressionAdmission::UnprovenInterpolation => {
                        Assignable
                    }
                };
            }
            let inference = if value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification())
                .is_ok_and(|value| value.into_known().is_ok())
                && (expression.is_value_dependent() || expression.requires_declared_assignment())
            {
                ValueCheckEvidence::Resolved
            } else {
                inference
            };
            check_constraint_value(expected, value, config, inference, provider_custom_types)
        }
    }
}

fn check_constraint_value<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    config: &'s ProviderContext,
    inference: ValueCheckEvidence<'_>,
    provider_custom_types: ProviderCustomTypeValidation,
) -> TypeExprValueCheck<'s> {
    use TypeExprValueCheck::{Assignable, Mismatch};
    let check_with = |expected: &TypeExpr,
                      value: &Value<P, B>,
                      evidence: Result<
        ValueCheckEvidence<'_>,
        crate::parser::retained::MissingEvidence,
    >| {
        let inference = match evidence {
            Ok(inference) => inference,
            Err(error) => {
                return Mismatch(TypeExprValueError::InvalidAccess {
                    error: error.into(),
                });
            }
        };
        check_type_expr_value_inner_with_mode(
            expected,
            value,
            config,
            inference,
            provider_custom_types,
        )
    };
    let check =
        |expected: &TypeExpr, value: &Value<P, B>| check_with(expected, value, Ok(inference));
    if let TypeExpr::UnloadedSchemaType(_) = expected {
        return match super::resolve_type_expr(expected, config) {
            Ok(TypeExpr::UnloadedSchemaType(_)) => {
                // Provider declarations can only refine String, Int or Float.
                // Missing schemas cannot make a concrete container or another
                // primitive into one of those scalar types.
                match value {
                    Value::Concrete(
                        ConcreteValue::String(_)
                        | ConcreteValue::Int(_)
                        | ConcreteValue::Float(_)
                        | ConcreteValue::EnumIdentifier(_)
                        | ConcreteValue::CanonicalEnum(_),
                    ) => deferred_provider_check(expected, value),
                    Value::Concrete(_) => Mismatch(mismatch(expected, value)),
                    Value::Deferred(DeferredValue::Secret(_)) => {
                        unreachable!("secret values are checked at the boundary")
                    }
                    Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
                        TypeExprValueCheck::all(deferred.values()[1..].iter().enumerate().map(
                            |(index, value)| {
                                check_with(expected, value, inference.step(|e| e.branch(index)))
                            },
                        ))
                    }
                    Value::Deferred(DeferredValue::Coalesce { value, default }) => {
                        TypeExprValueCheck::all(
                            [value.as_ref(), default.as_ref()]
                                .into_iter()
                                .map(|value| check(expected, value)),
                        )
                    }
                    Value::Deferred(_) => deferred_provider_check(expected, value),
                    crate::resource::Value::Reference(never) => {
                        match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
                    }
                    crate::resource::Value::Conversion(never) => {
                        match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
                    }
                }
            }
            Ok(resolved) => check(&resolved, value),
            Err(error) => Mismatch(validation_mismatch(expected, value, error.to_string())),
        };
    }
    if let TypeExpr::Union(members) = expected {
        return TypeExprValueCheck::any(
            members.iter().map(|member| check(member, value)),
            mismatch(expected, value),
        );
    }
    match value {
        Value::Deferred(DeferredValue::ModuleIf(deferred)) => {
            return TypeExprValueCheck::all(deferred.values()[1..].iter().enumerate().map(
                |(index, branch)| check_with(expected, branch, inference.step(|e| e.branch(index))),
            ));
        }
        Value::Deferred(DeferredValue::ResourceRef { .. }) => {
            return if matches!(expected, TypeExpr::StringLiteral(_) | TypeExpr::Ref(_)) {
                Mismatch(mismatch(expected, value))
            } else {
                Assignable
            };
        }
        Value::Deferred(
            DeferredValue::FunctionCall { .. }
            | DeferredValue::ResolvedFunctionCall { .. }
            | DeferredValue::Unavailable { .. }
            | DeferredValue::Unknown(_)
            | DeferredValue::Placeholder(_),
        ) => return Assignable,
        Value::Deferred(
            DeferredValue::Access(_)
            | DeferredValue::IntegerArithmetic(_)
            | DeferredValue::Interpolation(_),
        ) => {
            // Static admission already consumed all authored operands and branches.
            return match inference {
                ValueCheckEvidence::Authored(_) => Assignable,
                ValueCheckEvidence::Resolved | ValueCheckEvidence::UpstreamExport => {
                    Mismatch(mismatch(expected, value))
                }
            };
        }
        Value::Deferred(DeferredValue::BindingRef { .. }) => return Assignable,
        Value::Deferred(DeferredValue::Coalesce { value, default }) => {
            return TypeExprValueCheck::all(
                [value.as_ref(), default.as_ref()]
                    .into_iter()
                    .enumerate()
                    .map(|(index, value)| {
                        check_with(
                            expected,
                            value,
                            inference.step(|e| e.coalesce_operand(index)),
                        )
                    }),
            );
        }
        Value::Deferred(DeferredValue::Secret(_)) => {
            unreachable!("secret values are checked at the boundary")
        }
        Value::Concrete(_) => {}
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
    let matches_scalar = match (expected, value) {
        (
            TypeExpr::String,
            Value::Concrete(ConcreteValue::String(_) | ConcreteValue::CanonicalEnum(_)),
        ) => true,
        (TypeExpr::String, Value::Concrete(ConcreteValue::EnumIdentifier(identifier))) => {
            is_qualified_enum_identifier(identifier.as_str())
        }
        (TypeExpr::Bool, Value::Concrete(ConcreteValue::Bool(_))) => true,
        (TypeExpr::Int, Value::Concrete(ConcreteValue::Int(_))) => true,
        (TypeExpr::Float, Value::Concrete(ConcreteValue::Float(_) | ConcreteValue::Int(_))) => true,
        (TypeExpr::Duration, Value::Concrete(ConcreteValue::Duration(_))) => true,
        (TypeExpr::StringLiteral(literal), Value::Concrete(ConcreteValue::String(actual))) => {
            actual == literal
        }
        _ => false,
    };
    if matches_scalar {
        return Assignable;
    }
    match expected {
        TypeExpr::String
        | TypeExpr::Bool
        | TypeExpr::Int
        | TypeExpr::Float
        | TypeExpr::Duration
        | TypeExpr::StringLiteral(_) => Mismatch(mismatch(expected, value)),
        TypeExpr::UnloadedSchemaType(_) => deferred_provider_check(expected, value),
        TypeExpr::Simple(name) => {
            let declaration = name.declaration();
            TypeExprValueCheck::from_result(
                match value
                    .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                    .map(|proof| proof.into_classification())
                {
                    Ok(crate::resource::knowledge::Classification::Known(value)) => {
                        validate_builtin_custom_type(declaration, &value)
                    }
                    Ok(
                        crate::resource::knowledge::Classification::ShapeKnown(_)
                        | crate::resource::knowledge::Classification::Pending(_)
                        | crate::resource::knowledge::Classification::Failed(_),
                    )
                    | Err(_) => Ok(()),
                }
                .map_err(|error| match error {
                    crate::schema::TypeError::TypeMismatch { .. } => mismatch(expected, value),
                    error => validation_mismatch(expected, value, error.to_string()),
                }),
            )
        }
        TypeExpr::List(inner) => match value {
            Value::Concrete(ConcreteValue::List(items)) => {
                TypeExprValueCheck::all(items.iter().enumerate().map(|(index, item)| {
                    check_with(inner, item, inference.step(|e| e.element(index)))
                        .prepend(TypeExprValuePathSegment::ListIndex(index))
                }))
            }
            Value::Concrete(ConcreteValue::StringList(items)) => {
                TypeExprValueCheck::all(items.iter().enumerate().map(|(index, item)| {
                    check(inner, &Value::Concrete(ConcreteValue::String(item.clone())))
                        .prepend(TypeExprValuePathSegment::ListIndex(index))
                }))
            }
            _ => Mismatch(mismatch(expected, value)),
        },
        TypeExpr::Map(inner) => match value {
            Value::Concrete(ConcreteValue::Map(entries)) => {
                TypeExprValueCheck::all(entries.iter().map(|(key, item)| {
                    check_with(inner, item, inference.step(|e| e.field(key)))
                        .prepend(TypeExprValuePathSegment::MapKey(key.clone()))
                }))
            }
            _ => Mismatch(mismatch(expected, value)),
        },
        TypeExpr::DottedUnresolved(_) => match super::resolve_type_expr(expected, config) {
            Ok(TypeExpr::DottedUnresolved(_)) => deferred_provider_check(expected, value),
            Ok(resolved) => check(&resolved, value),
            Err(error) => Mismatch(validation_mismatch(expected, value, error.to_string())),
        },
        TypeExpr::Ref(_) => Mismatch(mismatch(expected, value)),
        TypeExpr::SchemaType { owned } => {
            use crate::schema::RefinedScalarKind;
            if owned.has_empty_intersection() {
                return Mismatch(validation_mismatch(
                    expected,
                    value,
                    "empty intersection of scalar constraints".into(),
                ));
            }
            let supported = matches!(
                (owned.scalar_kind(), value),
                (
                    RefinedScalarKind::String,
                    Value::Concrete(
                        ConcreteValue::String(_)
                            | ConcreteValue::EnumIdentifier(_)
                            | ConcreteValue::CanonicalEnum(_)
                    )
                ) | (
                    RefinedScalarKind::Int,
                    Value::Concrete(ConcreteValue::Int(_))
                ) | (
                    RefinedScalarKind::Float,
                    Value::Concrete(ConcreteValue::Int(_) | ConcreteValue::Float(_))
                )
            );
            if !supported {
                return Mismatch(mismatch(expected, value));
            }
            if matches!(inference, ValueCheckEvidence::UpstreamExport)
                && let Value::Concrete(ConcreteValue::CanonicalEnum(canonical)) = value
                && let Err(error) = revalidate_upstream_enum(owned, canonical, config)
            {
                return if matches!(
                    error,
                    crate::parser::CustomTypeValidationError::ProvidersNotLoaded
                ) {
                    deferred_provider_check(expected, value)
                } else {
                    Mismatch(custom_type_validation_mismatch(expected, value, error))
                };
            }
            match provider_custom_types {
                ProviderCustomTypeValidation::Loaded => {
                    match match value
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                    {
                        Ok(crate::resource::knowledge::Classification::Known(value)) => {
                            validate_schema_custom_type_with_context(owned, &value, config)
                        }
                        Ok(
                            crate::resource::knowledge::Classification::ShapeKnown(_)
                            | crate::resource::knowledge::Classification::Pending(_)
                            | crate::resource::knowledge::Classification::Failed(_),
                        )
                        | Err(_) => Ok(()),
                    } {
                        Ok(()) => Assignable,
                        Err(crate::parser::CustomTypeValidationError::ProvidersNotLoaded) => {
                            deferred_provider_check(expected, value)
                        }
                        Err(error) => {
                            Mismatch(custom_type_validation_mismatch(expected, value, error))
                        }
                    }
                }
                ProviderCustomTypeValidation::Providerless if config.custom_types.is_partial() => {
                    match match value
                        .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                        .map(|proof| proof.into_classification())
                    {
                        Ok(crate::resource::knowledge::Classification::Known(value)) => {
                            validate_schema_custom_type_with_context(owned, &value, config)
                        }
                        Ok(
                            crate::resource::knowledge::Classification::ShapeKnown(_)
                            | crate::resource::knowledge::Classification::Pending(_)
                            | crate::resource::knowledge::Classification::Failed(_),
                        )
                        | Err(_) => Ok(()),
                    } {
                        Ok(()) => Assignable,
                        Err(
                            error @ crate::parser::CustomTypeValidationError::ProvidersNotLoaded,
                        ) if owned
                            .provider_names()
                            .all(|owner| !config.custom_types.may_defer(Some(owner))) =>
                        {
                            Mismatch(custom_type_validation_mismatch(expected, value, error))
                        }
                        Err(crate::parser::CustomTypeValidationError::ProvidersNotLoaded) => {
                            deferred_provider_check(expected, value)
                        }
                        Err(error) => {
                            Mismatch(custom_type_validation_mismatch(expected, value, error))
                        }
                    }
                }
                ProviderCustomTypeValidation::Providerless => {
                    deferred_provider_check(expected, value)
                }
            }
        }
        TypeExpr::Struct { fields } => match value {
            Value::Concrete(ConcreteValue::Map(entries)) => {
                let mut unknown = entries
                    .keys()
                    .filter(|key| !fields.iter().any(|(name, _)| name == *key))
                    .collect::<Vec<_>>();
                unknown.sort();
                if let Some(field) = unknown.first() {
                    let actual = entries
                        .get(*field)
                        .expect("unknown field came from the value map");
                    return Mismatch(TypeExprValueError::UnknownStructField {
                        path: Vec::new(),
                        expected: Box::new(expected.clone()),
                        actual: Box::new(ValueDescription::of(actual)),
                        field: (*field).clone(),
                    });
                }
                TypeExprValueCheck::all(fields.iter().map(|(field, field_type)| {
                    match entries.get(field) {
                        Some(value) => {
                            check_with(field_type, value, inference.step(|e| e.field(field)))
                                .prepend(TypeExprValuePathSegment::StructField(field.clone()))
                        }
                        None => Mismatch(TypeExprValueError::MissingStructField {
                            path: Vec::new(),
                            field: field.clone(),
                            expected: Box::new(field_type.clone()),
                        }),
                    }
                }))
            }
            _ => Mismatch(mismatch(expected, value)),
        },
        TypeExpr::Union(members) => TypeExprValueCheck::any(
            members.iter().map(|member| check(member, value)),
            mismatch(expected, value),
        ),
    }
}

fn inferred_value_check<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    actual: &TypeExpr,
    value: &Value<P, B>,
    config: &ProviderContext,
) -> TypeExprValueCheck<'s> {
    match inferred_type_assignment(expected, actual, &config.custom_types) {
        crate::schema::TypeAssignability::Assignable => TypeExprValueCheck::Assignable,
        crate::schema::TypeAssignability::Mismatch => {
            TypeExprValueCheck::Mismatch(TypeExprValueError::InferredTypeMismatch {
                path: Vec::new(),
                types: crate::schema::MismatchTypeNames::for_type_exprs(expected, actual),
            })
        }
        crate::schema::TypeAssignability::Unchecked(evidence) => {
            TypeExprValueCheck::Deferred(TypeExprValueDeferral {
                path: Vec::new(),
                expected: Box::new(expected.clone()),
                actual: Box::new(ValueDescription::of(value)),
                reason: crate::parser::CustomTypeValidationError::ProvidersNotLoaded,
                provider_types: evidence.into_types().collect(),
                additional: Vec::new(),
                brand: std::marker::PhantomData,
            })
        }
    }
}

/// Internal parser seam preserving deferred provider evidence. The caller
/// consumes the outcome using the authority carried by `config`; public
/// validation and resolver APIs use the witness-carrying entry points above.
#[cfg(test)]
pub(crate) fn check_type_expr_value_with_context<'s, P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    config: TypecheckProviderContext<'s>,
    inference: OrdinaryJudgedExpr<'_>,
) -> TypeExprValueCheck<'s> {
    check_type_expr_value_inner(expected, value, config, inference)
}

fn mismatch<P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
) -> TypeExprValueError {
    let hint = matches!(
        (expected, value),
        (TypeExpr::Bool, Value::Concrete(ConcreteValue::String(_)))
    )
    .then_some("Use true or false.");
    TypeExprValueError::Mismatch {
        path: Vec::new(),
        expected: Box::new(expected.clone()),
        actual: Box::new(ValueDescription::of(value)),
        validator_message: None,
        hint,
    }
}

pub(crate) fn value_kind_name<P: PlaceholderKind, B: BindingAddress>(
    value: &Value<P, B>,
) -> &'static str {
    match value {
        Value::Concrete(ConcreteValue::String(_)) => "String",
        Value::Concrete(ConcreteValue::EnumIdentifier(_))
        | Value::Concrete(ConcreteValue::CanonicalEnum(_)) => "enum",
        Value::Concrete(ConcreteValue::Int(_)) => "Int",
        Value::Concrete(ConcreteValue::Float(_)) => "Float",
        Value::Concrete(ConcreteValue::Bool(_)) => "Bool",
        Value::Concrete(ConcreteValue::Duration(_)) => "Duration",
        Value::Concrete(ConcreteValue::List(_)) | Value::Concrete(ConcreteValue::StringList(_)) => {
            "list"
        }
        Value::Concrete(ConcreteValue::Map(_)) => "map",
        Value::Deferred(DeferredValue::ResourceRef { .. }) => "resource attribute value",
        Value::Deferred(DeferredValue::BindingRef { .. }) => "binding value",
        Value::Deferred(DeferredValue::Coalesce { .. }) => "coalesce value",
        Value::Deferred(DeferredValue::Interpolation(_)) => "String",
        Value::Deferred(
            DeferredValue::FunctionCall { .. } | DeferredValue::ResolvedFunctionCall { .. },
        ) => "function result",
        Value::Deferred(DeferredValue::Unavailable { .. }) => "unavailable value",
        Value::Deferred(DeferredValue::Access(_)) => "access value",
        Value::Deferred(DeferredValue::ModuleIf(_)) => "conditional value",
        Value::Deferred(DeferredValue::IntegerArithmetic(_)) => "Int",
        Value::Deferred(DeferredValue::Secret(_)) => "secret value",
        Value::Deferred(DeferredValue::Unknown(_)) => "unknown value",
        Value::Deferred(DeferredValue::Placeholder(_)) => "module argument value",
        crate::resource::Value::Reference(never) => {
            match *<P as crate::resource::ValueKind>::no_reference_payload::<B>(never) {}
        }
        crate::resource::Value::Conversion(never) => {
            match *<P as crate::resource::ValueKind>::no_conversion_payload::<B>(never) {}
        }
    }
}

fn validation_mismatch<P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    message: String,
) -> TypeExprValueError {
    TypeExprValueError::Mismatch {
        path: Vec::new(),
        expected: Box::new(expected.clone()),
        actual: Box::new(ValueDescription::of(value)),
        validator_message: Some(message.into_boxed_str()),
        hint: None,
    }
}

fn revalidate_upstream_enum(
    expected: &crate::parser::ResolvedSchemaType,
    value: &crate::resource::CanonicalEnumValue,
    config: &ProviderContext,
) -> Result<(), crate::parser::CustomTypeValidationError> {
    let enumeration = match expected.resolve_projection(config)? {
        Some(declaration)
            if matches!(
                declaration.raw_shape(),
                crate::schema::RawShape::Enum { .. }
            ) =>
        {
            Some(declaration)
        }
        Some(_) => None,
        None => config.enum_declaration(expected)?,
    };
    if let Some(enumeration) = enumeration {
        crate::resource::EnumValueResolver::new(&enumeration)
            .resolve_state_text(value.api_value())
            .map_err(
                |error| crate::parser::CustomTypeValidationError::InvalidDeclarationValue {
                    owner: expected
                        .provider_names()
                        .next()
                        .expect("nonempty owners")
                        .into(),
                    identity: expected.identity().clone(),
                    error: Box::new(error),
                },
            )?;
    }
    Ok(())
}

fn custom_type_validation_mismatch<P: PlaceholderKind, B: BindingAddress>(
    expected: &TypeExpr,
    value: &Value<P, B>,
    error: crate::parser::CustomTypeValidationError,
) -> TypeExprValueError {
    TypeExprValueError::CustomTypeValidation {
        path: Vec::new(),
        expected: Box::new(expected.clone()),
        actual: Box::new(ValueDescription::of(value)),
        error: Box::new(error),
    }
}

fn is_qualified_enum_identifier(identifier: &str) -> bool {
    identifier.contains('.')
}

pub(crate) fn inferred_type_assignment<'s>(
    expected: &'s TypeExpr,
    actual: &'s TypeExpr,
    catalog: &crate::parser::ProviderCustomTypes,
) -> crate::schema::TypeAssignability<'s> {
    match (
        super::lift_type_expr(actual),
        super::lift_type_expr(expected),
    ) {
        (Some(actual), Some(expected)) => {
            match crate::schema::TypeInSchema::schemaless(&actual)
                .assignment_to(expected.assignment_sink(catalog))
            {
                crate::schema::TypeAssignability::Assignable => {
                    crate::schema::TypeAssignability::Assignable
                }
                crate::schema::TypeAssignability::Mismatch => {
                    crate::schema::TypeAssignability::Mismatch
                }
                crate::schema::TypeAssignability::Unchecked(evidence) => {
                    let mut types = evidence.into_types();
                    let first = types
                        .next()
                        .expect("an unchecked assignment retains at least one identity");
                    crate::schema::TypeAssignability::Unchecked(
                        crate::schema::TypeAssignmentDeferral::new(first).with_additional(types),
                    )
                }
            }
        }
        (None, _) | (_, None) => crate::schema::TypeAssignability::Unchecked(
            crate::schema::TypeAssignmentDeferral::new(actual.clone()),
        ),
    }
}

#[cfg(test)]
fn inferred_type_fits(expected: &TypeExpr, actual: &TypeExpr) -> bool {
    inferred_type_assignment(
        expected,
        actual,
        crate::schema::assignment_catalog_without_edges_for_test(),
    )
    .require_loaded()
    .unwrap_or(false)
}

/// Directional compatibility for a declared source flowing into a declared sink.
#[cfg(test)]
mod tests {
    #[test]
    fn function_promise_unknown_parameter_text() {
        use super::*;
        assert_eq!(
            format_function_type_promise_error(
                "f",
                FunctionTypePosition::Parameter("x"),
                &TypeExpr::String,
                FunctionTypeSource::Unknown,
            ),
            "function 'f': parameter 'x' is declared as String, but its argument has no known type, so validate cannot prove it fits. Pass a value known at validate, or give the argument a type that proves it fits."
        );
    }

    #[test]
    fn function_promise_unknown_return_text() {
        use super::*;
        assert_eq!(
            format_function_type_promise_error(
                "f",
                FunctionTypePosition::Return,
                &TypeExpr::String,
                FunctionTypeSource::Unknown,
            ),
            "function 'f': return value is declared as String, but the body has no known type, so validate cannot prove it fits. Pass a value known at validate, or give the return value a type that proves it fits."
        );
    }

    #[test]
    fn round2_2_embedded_causes_do_not_repeat_in_source_chains() {
        use super::*;
        let value: crate::resource::Value = crate::resource::Value::Concrete(
            crate::resource::ConcreteValue::String("fixture".into()),
        );
        let cause = crate::parser::CustomTypeValidationError::ProvidersNotLoaded;
        let custom_cause = cause.to_string();
        for (error, cause_text) in [
            (
                TypeExprValueError::InvalidAccess {
                    error: crate::static_type::InferenceError::UnknownType {
                        reason: "access-cause-marker".into(),
                    },
                },
                "access-cause-marker".into(),
            ),
            (
                TypeExprValueError::CustomTypeValidation {
                    path: vec![],
                    expected: Box::new(TypeExpr::String),
                    actual: Box::new(crate::ValueDescription::of(&value)),
                    error: Box::new(cause),
                },
                custom_cause,
            ),
        ] {
            let display = error.to_string();
            let mut rendered = display.clone();
            let mut source = std::error::Error::source(&error);
            while let Some(cause) = source {
                rendered.push_str(&format!("\n{cause}"));
                source = cause.source();
            }
            assert_eq!(rendered.matches(&cause_text).count(), 1, "{rendered}");
            assert_eq!(
                rendered, display,
                "existing Display is the complete main diagnostic"
            );
        }
    }
    use crate::schema::{PatternAttributeSchema, PatternAttributeType, PatternResourceSchema};

    use indexmap::IndexMap;

    use super::*;
    use crate::parser::ResourceTypePath;
    use crate::resource::{
        ApplyTimeUnknown, AuthoredConcreteValue as ConcreteValue,
        AuthoredDeferredValue as DeferredValue, AuthoredValue as Value, CanonicalEnumValue,
        RelativeBindingName,
    };
    use crate::schema::TypeIdentity;

    fn check(expected: &TypeExpr, value: &Value) -> Result<(), TypeExprValueError> {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let missing = crate::parser::retained::value_dependent_judgement_for_test();
        check_type_expr_value_inner(
            expected,
            value,
            TypecheckProviderContext::for_parser(&config),
            missing.ordinary().unwrap(),
        )
        .require_provider_schemas()
    }

    fn check_source(expected: &TypeExpr, source: &str) -> Result<(), TypeExprValueError> {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::parse_and_resolve(source).unwrap();
        let schemas = crate::schema::SchemaRegistry::new();
        let loaded = crate::config_loader::load_buffer_configuration(
            &parsed,
            &schemas,
            &config,
            crate::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        let expression = loaded
            .judged()
            .report()
            .binding(&RelativeBindingName::new("result"))
            .unwrap();
        check_type_expr_value_inner(
            expected,
            loaded.parsed().variables["result"].as_value(),
            TypecheckProviderContext::for_parser(&config),
            expression.ordinary().unwrap(),
        )
        .require_provider_schemas()
    }

    fn round6_pending_boundary_probe(
        declared: &str,
        value: &str,
    ) -> (
        crate::parser::retained::ExpressionAdmission,
        bool,
        BoundaryValueCheck,
    ) {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let expected = crate::parser::parse_type_expr_str(declared, &config).unwrap();
        let parsed = crate::parser::parse_and_resolve(&format!(
            "arguments {{ unknown: Int }}\nlet result = {value}\n"
        ))
        .unwrap();
        let schemas = crate::schema::SchemaRegistry::new();
        let loaded = crate::config_loader::load_buffer_configuration(
            &parsed,
            &schemas,
            &config,
            crate::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        let expression = loaded
            .judged()
            .report()
            .binding(&RelativeBindingName::new("result"))
            .unwrap()
            .ordinary()
            .unwrap();
        let value = loaded.parsed().variables["result"].as_value();
        let admission = crate::parser::retained::admit_ordinary_with_context(
            expression,
            &expected,
            crate::parser::retained::AdmissionContext::Boundary,
            &config,
        )
        .unwrap();
        // HEAD uses this providerless value checker at module boundaries. A
        // Deferred result is accepted while the session records its pending type.
        let main = check_type_expr_value_providerless(&expected, value, &config, expression);
        assert!(!matches!(main, TypeExprValueCheck::Mismatch(_)), "{main:?}");
        let main_deferred = matches!(main, TypeExprValueCheck::Deferred(_));
        let boundary =
            crate::validation::deferred_types::with_session_for_test(&config, |session| {
                TypecheckProviderContext::for_session(session).check_boundary_values_at(
                    &expected,
                    value,
                    expression,
                    crate::validation::deferred_types::ProviderTypeCheckSite::directory_scoped(
                        "round-6 pending boundary probe",
                    ),
                )
            });
        (admission, main_deferred, boundary)
    }

    #[test]
    fn round8_boundary_accepts_a_known_scalar_anywhere_in_the_evaluated_value() {
        for (declared, value) in [
            ("list(Ipv4Cidr)", r#"['10.0.0.0/16', "${unknown}"]"#),
            (
                "map(Ipv4Cidr)",
                r#"{ a = '10.0.0.0/16', b = "${unknown}" }"#,
            ),
            (
                "struct { c: Ipv4Cidr, rest: list(list(Int)) }",
                r#"{ c = "${unknown}", rest = [[1]] }"#,
            ),
        ] {
            let (_, _, boundary) = round6_pending_boundary_probe(declared, value);
            assert!(
                matches!(boundary, BoundaryValueCheck::Accepted),
                "{value}: {boundary:?}"
            );
        }
    }

    #[test]
    fn round9_known_empty_collection_siblings_are_known_parts() {
        // carina#4646 tracks these accepted containers with an unknown CIDR leaf.
        for value in [
            r#"{ c = "${''}${unknown}", rest = [] }"#,
            r#"{ c = "${''}${unknown}", rest = [[]] }"#,
        ] {
            let (_, _, boundary) = round6_pending_boundary_probe(
                "struct { c: Ipv4Cidr, rest: list(list(Int)) }",
                value,
            );
            assert!(
                matches!(boundary, BoundaryValueCheck::Accepted),
                "{value}: {boundary:?}"
            );
        }
    }

    #[test]
    fn round9_selected_empty_collection_is_a_known_part() {
        for (declared, value) in [
            (
                "list(Ipv4Cidr)",
                r#"if true { [] } else { ["${unknown}"] }"#,
            ),
            (
                "map(Ipv4Cidr)",
                r#"if true { {} } else { { k = "${unknown}" } }"#,
            ),
        ] {
            let (_, _, boundary) = round6_pending_boundary_probe(declared, value);
            assert!(
                matches!(boundary, BoundaryValueCheck::Accepted),
                "{value}: {boundary:?}"
            );
        }
    }

    #[test]
    fn round8_module_template_annotation_keeps_a_known_builtin_sibling() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .unwrap();
        std::fs::write(
            directory.path().join("main.crn"),
            "arguments { a: struct { e: String, n: String } }\nattributes { o: struct { e: 'dev' | 'prod', n: String } = { e = lower('DEV'), n = a.n } }\n",
        ).unwrap();
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let path = crate::paths::ResolvedPath::new(directory.path()).unwrap();
        let module = crate::module_resolver::load_module_with_diagnostics(&path, &config).unwrap();
        let schemas = crate::schema::SchemaRegistry::new();
        let mut template = module.preflight().unwrap();
        crate::validation::deferred_types::with_session_for_test(&config, |session| {
            assert!(template.resolve_type_exprs(session).unwrap().is_empty());
        });
        let configuration = template.judge(&schemas, &config);
        let parsed = configuration.judged().parsed();
        let parameter = &parsed.attribute_params[0];
        let crate::parser::BoundaryExpression::Value(value) = parameter.value.as_ref().unwrap()
        else {
            panic!("annotation value");
        };
        let value = value.as_value();
        let boundary = TypecheckProviderContext::providerless(&config).check_boundary_values_at(
            parameter.static_type.as_ref().unwrap(),
            value,
            parameter.judgement().unwrap().ordinary().unwrap(),
            crate::validation::deferred_types::ProviderTypeCheckSite::directory_scoped(
                "known module annotation sibling",
            ),
        );
        assert!(
            matches!(boundary, BoundaryValueCheck::Accepted),
            "value={value:#?}; knowledge={:#?}; boundary={boundary:#?}",
            value
                .knowledge(&crate::resource::knowledge::KnowledgeContext::validation())
                .map(|proof| proof.into_classification()),
        );
    }

    #[test]
    fn round6_pending_struct_accepts_an_unproven_sibling_like_main() {
        use crate::parser::retained::ExpressionAdmission;

        let (admission, main_deferred, boundary) = round6_pending_boundary_probe(
            "struct { v: Pending, c: Ipv4Cidr }",
            r#"{ v = 'x', c = "${unknown}" }"#,
        );
        assert_eq!(admission, ExpressionAdmission::UnprovenInterpolation);
        assert!(main_deferred);
        assert!(
            matches!(boundary, BoundaryValueCheck::Accepted),
            "{boundary:?}"
        );

        let (admission, main_deferred, boundary) =
            round6_pending_boundary_probe("Ipv4Cidr", r#""${unknown}""#);
        assert_eq!(admission, ExpressionAdmission::UnprovenInterpolation);
        assert!(!main_deferred);
        assert!(
            matches!(boundary, BoundaryValueCheck::Unproven(_)),
            "{boundary:?}"
        );
    }

    #[test]
    fn boundary_pending_union_is_accepted_in_both_orders_like_main() {
        use crate::parser::retained::ExpressionAdmission;

        for declared in ["Ipv4Cidr | Pending", "Pending | Ipv4Cidr"] {
            let (admission, main_deferred, boundary) =
                round6_pending_boundary_probe(declared, r#""${unknown}""#);
            assert!(
                matches!(admission, ExpressionAdmission::ProviderPending(_)),
                "{declared}: {admission:?}; boundary: {boundary:?}"
            );
            assert!(!main_deferred, "{declared}");
            assert!(
                matches!(boundary, BoundaryValueCheck::Accepted),
                "{declared}: {boundary:?}"
            );
        }
    }

    #[test]
    fn boundary_union_with_string_proves_fit_but_int_does_not() {
        use crate::parser::retained::ExpressionAdmission;

        for declared in ["Ipv4Cidr | String", "String | Ipv4Cidr"] {
            let (admission, _, boundary) =
                round6_pending_boundary_probe(declared, r#""${unknown}""#);
            assert_eq!(
                admission,
                ExpressionAdmission::DeferredInterpolation,
                "{declared}"
            );
            assert!(
                matches!(boundary, BoundaryValueCheck::Accepted),
                "{declared}: {boundary:?}"
            );
        }
        for declared in ["Ipv4Cidr | Int", "Int | Ipv4Cidr"] {
            let (admission, _, boundary) =
                round6_pending_boundary_probe(declared, r#""${unknown}""#);
            assert_eq!(
                admission,
                ExpressionAdmission::UnprovenInterpolation,
                "{declared}"
            );
            assert!(
                matches!(boundary, BoundaryValueCheck::Unproven(_)),
                "{declared}: {boundary:?}"
            );
        }
    }

    #[test]
    fn ref_parameter_rejects_literal_and_attribute_values() {
        let expected = TypeExpr::Ref(ResourceTypePath::new("awscc", "ec2.Vpc"));
        for value in [
            string("vpc-123"),
            Value::resource_ref("vpc", "vpc_id", Vec::new()),
        ] {
            assert!(
                matches!(
                    check(&expected, &value),
                    Err(TypeExprValueError::Mismatch {
                        expected,
                        ..
                    }) if expected.as_ref() == &TypeExpr::Ref(
                        ResourceTypePath::new("awscc", "ec2.Vpc")
                    )
                ),
                "resource-type annotations accept handles only: {value:?}",
            );
        }
    }

    fn check_with_config(
        expected: &TypeExpr,
        value: &Value,
        config: &ProviderContext,
    ) -> Result<(), TypeExprValueError> {
        check_type_expr_value_inner(
            expected,
            value,
            TypecheckProviderContext::for_parser(config),
            crate::parser::retained::value_dependent_judgement_for_test()
                .ordinary()
                .unwrap(),
        )
        .require_provider_schemas()
    }

    #[test]
    fn inline_named_sink_consumes_judge_policy() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::parse_and_resolve(
            "let source = test.r.typed {}\nlet constructed = \"${source.name}\"\n",
        )
        .unwrap();
        let report = crate::parser::retained::judge_expressions(
            &parsed,
            &crate::schema::SchemaRegistry::new(),
            &config,
            crate::upstream_exports::UpstreamTypeSource::Unavailable,
        );
        let expression = report
            .binding(&RelativeBindingName::new("constructed"))
            .unwrap();
        let expected = TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                "test",
                TypeIdentity::new(Some("test"), ["r"], "RoleName"),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };
        let judged = crate::parser::retained::admit_expression(expression, &expected).is_ok();
        let location = parsed
            .parser_binding_metadata
            .syntax()
            .expressions()
            .binding(&RelativeBindingName::new("constructed"))
            .unwrap()
            .location();
        let inline = check_type_expr_value_inner(
            &expected,
            parsed.variables["constructed"].as_value(),
            TypecheckProviderContext::for_parser(&config),
            (report.expression(location).unwrap()).ordinary().unwrap(),
        )
        .require_provider_schemas()
        .is_ok();
        assert_eq!(inline, judged, "inline admission diverged from the judge");
    }

    #[test]
    fn nested_interpolation_consumes_each_child_judgement() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let parsed = crate::parser::parse_and_resolve("let source = test.r.Typed {}\nlet items = [\"${source.name}\"]\nlet fields = { key = \"${source.name}\" }\n").unwrap();
        let expected = TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                "test",
                TypeIdentity::new(Some("test"), ["r"], "RoleName"),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };
        let report = parsed.expression_report();
        for (name, sink) in [
            ("items", TypeExpr::List(Box::new(expected.clone()))),
            ("fields", TypeExpr::Map(Box::new(expected.clone()))),
        ] {
            let result = check_type_expr_value_inner(
                &sink,
                parsed.variables[name].as_value(),
                TypecheckProviderContext::for_parser(&config),
                (report.binding(&RelativeBindingName::new(name)).unwrap())
                    .ordinary()
                    .unwrap(),
            )
            .require_provider_schemas();
            assert!(result.is_ok(), "{name}: {result:?}");
        }
    }

    #[test]
    fn inferred_schema_type_compatibility_uses_identity_not_routing_owner_set() {
        use crate::parser::{NonEmptySchemaTypeOwners, OwnedTypeIdentity, SchemaTypeOwner};

        let identity = TypeIdentity::new(Some("aws"), ["iam", "Role"], "Arn");
        let expected = TypeExpr::SchemaType {
            owned: OwnedTypeIdentity::with_owners(
                identity.clone(),
                NonEmptySchemaTypeOwners::try_from_iter([
                    SchemaTypeOwner::Provider("aws".to_string()),
                    SchemaTypeOwner::Provider("awscc".to_string()),
                ])
                .expect("two annotation owners are non-empty"),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };
        let actual = TypeExpr::SchemaType {
            owned: OwnedTypeIdentity::provider(
                "aws",
                identity,
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };

        assert!(
            inferred_type_fits(&expected, &actual),
            "routing provenance must not make one semantic type incompatible with itself"
        );
    }

    fn string(value: &str) -> Value {
        Value::Concrete(ConcreteValue::String(value.to_string().into()))
    }

    #[test]
    fn nested_checks_preserve_deferral_without_hiding_sibling_mismatches() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let unknown = crate::parser::parse_type_expr_str("Count", &config).unwrap();
        let check = |expected: &TypeExpr, value: &Value| {
            check_type_expr_value_providerless(
                expected,
                value,
                &config,
                crate::parser::retained::value_dependent_judgement_for_test()
                    .ordinary()
                    .unwrap(),
            )
        };
        let value = Value::Concrete(ConcreteValue::Int(3));
        for members in [
            vec![unknown.clone(), TypeExpr::Bool],
            vec![TypeExpr::Bool, unknown.clone()],
        ] {
            assert!(matches!(
                check(&TypeExpr::Union(members), &value),
                TypeExprValueCheck::Deferred(TypeExprValueDeferral {
                    reason: crate::parser::CustomTypeValidationError::ProvidersNotLoaded,
                    ..
                })
            ));
        }
        let expected = TypeExpr::Struct {
            fields: vec![("count".into(), unknown), ("flag".into(), TypeExpr::Bool)],
        };
        let mut entries = IndexMap::from([
            ("count".into(), value),
            ("flag".into(), Value::Concrete(ConcreteValue::Bool(true))),
        ]);
        assert!(matches!(
            check(
                &expected,
                &Value::Concrete(ConcreteValue::Map(entries.clone()))
            ),
            TypeExprValueCheck::Deferred(_)
        ));
        entries.insert("flag".into(), string("wrong"));
        assert!(matches!(
            check(&expected, &Value::Concrete(ConcreteValue::Map(entries))),
            TypeExprValueCheck::Mismatch(_)
        ));
    }

    #[test]
    fn unloaded_declaration_scalar_kind_is_a_typed_outcome() {
        let annotation = crate::parser::parse_type_expr_str(
            "Count",
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let declaration = super::super::lift_type_expr(&annotation).unwrap();
        assert!(
            matches!(crate::provider::identified_custom_type_scalar_kind(&declaration), Err(unloaded) if unloaded.identity() == &TypeIdentity::bare("Count"))
        );
    }

    #[test]
    fn providerless_bare_annotation_defers_literal_validation() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let expected = crate::parser::parse_type_expr_str("Count", &config).unwrap();
        let value = Value::Concrete(ConcreteValue::Int(3));
        let unloaded = check_type_expr_value_inner(
            &expected,
            &value,
            TypecheckProviderContext::for_parser(&config),
            crate::parser::retained::value_dependent_judgement_for_test()
                .ordinary()
                .unwrap(),
        );
        let providerless = check_type_expr_value_providerless(
            &expected,
            &value,
            &config,
            crate::parser::retained::value_dependent_judgement_for_test()
                .ordinary()
                .unwrap(),
        );
        assert_eq!(providerless, unloaded);
        assert!(
            matches!(providerless, TypeExprValueCheck::Deferred(_)),
            "an unknown bare type must retain its deferred provider check"
        );
        providerless_check(&expected, &value)
            .expect("an unloaded bare declaration must defer in providerless mode");
    }

    #[test]
    fn providerless_unloaded_annotation_rejects_non_scalar_values() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let expected = crate::parser::parse_type_expr_str("AwsAccountId", &config).unwrap();
        for value in [
            Value::Concrete(ConcreteValue::Bool(true)),
            Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(1))),
            Value::Concrete(ConcreteValue::List(vec![string("account")])),
            Value::Concrete(ConcreteValue::StringList(vec!["account".into()])),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
            Value::Concrete(ConcreteValue::Map(IndexMap::from([(
                "id".into(),
                string("account"),
            )]))),
            Value::Deferred(DeferredValue::Secret(
                crate::resource::SecretPayload::from_observation(Value::Concrete(
                    ConcreteValue::Bool(true),
                )),
            )),
        ] {
            assert!(
                matches!(
                    check_type_expr_value_providerless(
                        &expected,
                        &value,
                        &config,
                        crate::parser::retained::value_dependent_judgement_for_test()
                            .ordinary()
                            .unwrap(),
                    ),
                    TypeExprValueCheck::Mismatch(_)
                ),
                "a provider scalar cannot accept {value:?}"
            );
        }
    }

    #[test]
    fn check_type_expr_value_providerless_with_loaded_catalog_rejects_unloaded_typo() {
        let expected = crate::parser::parse_type_expr_str(
            "UndeclaredAccountId",
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let config = ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                Default::default(),
                Box::new(|_, _| panic!("providerless checking must not validate")),
            ),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        };
        let result = check_type_expr_value_providerless(
            &expected,
            &string("account"),
            &config,
            crate::parser::retained::value_dependent_judgement_for_test()
                .ordinary()
                .unwrap(),
        );
        assert!(
            matches!(&result, TypeExprValueCheck::Mismatch(_)),
            "{result:?}"
        );
        let TypeExprValueCheck::Mismatch(error) = result else {
            unreachable!()
        };
        assert!(
            error
                .to_string()
                .contains("unknown custom type 'UndeclaredAccountId'"),
            "{error}"
        );
    }

    #[test]
    fn providerless_union_preserves_a_deferred_member() {
        let unknown = crate::parser::parse_type_expr_str(
            "Count",
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap();
        let expected = TypeExpr::Union(vec![TypeExpr::Bool, unknown]);
        providerless_check(&expected, &Value::Concrete(ConcreteValue::Int(3)))
            .expect("an unresolved union member cannot prove a mismatch");
    }

    #[test]
    fn providerless_schema_literals_use_the_declared_scalar_kind() {
        use crate::schema::RefinedScalarKind;

        for (kind, value, assignable) in [
            (
                RefinedScalarKind::Int,
                Value::Concrete(ConcreteValue::Int(3)),
                true,
            ),
            (RefinedScalarKind::Int, string("3"), false),
            (
                RefinedScalarKind::Float,
                Value::Concrete(ConcreteValue::Int(3)),
                true,
            ),
            (
                RefinedScalarKind::Float,
                Value::Concrete(ConcreteValue::Float(crate::finite(3.5))),
                true,
            ),
            (RefinedScalarKind::Float, string("3.5"), false),
            (RefinedScalarKind::String, string("value"), true),
            (
                RefinedScalarKind::String,
                Value::Concrete(ConcreteValue::Int(3)),
                false,
            ),
        ] {
            let expected = TypeExpr::SchemaType {
                owned: crate::parser::OwnedTypeIdentity::provider(
                    "mock",
                    TypeIdentity::bare("Count"),
                    kind,
                )
                .unbounded_witness_for_test(),
            };
            assert_eq!(
                providerless_check(&expected, &value).is_ok(),
                assignable,
                "{expected:?}: {value:?}"
            );
        }
    }

    #[test]
    fn inferred_schema_identity_widening_is_independent_of_catalog_state() {
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());
        let variants = |name| {
            let identity = TypeIdentity::from_dotted(name);
            [
                TypeExpr::SchemaType {
                    owned: crate::parser::OwnedTypeIdentity::provider(
                        "awscc",
                        identity.clone(),
                        crate::schema::RefinedScalarKind::String,
                    )
                    .unbounded_witness_for_test(),
                },
                crate::parser::resolve_custom_type_identity(&identity, &config)
                    .unwrap()
                    .unwrap(),
            ]
        };
        for broad in variants("aws.Arn") {
            for narrow in variants("aws.iam.Role.Arn") {
                assert!(inferred_type_fits(&broad, &narrow));
                assert!(!inferred_type_fits(&narrow, &broad));
            }
        }
    }

    #[test]
    fn inferred_schema_identity_widening_is_directional() {
        let schema_type = |name| TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                "awscc",
                TypeIdentity::from_dotted(name),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };
        let broad = schema_type("aws.Arn");
        let narrow = schema_type("aws.iam.Role.Arn");
        assert!(inferred_type_fits(&broad, &narrow));
        assert!(!inferred_type_fits(&narrow, &broad));
    }

    #[test]
    fn unloaded_nominal_type_cannot_be_a_validation_declaration() {
        let annotation = crate::parser::resolve_custom_type_identity(
            &TypeIdentity::bare("Count"),
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        )
        .unwrap()
        .unwrap();
        let declaration = super::super::lift_type_expr(&annotation).unwrap();
        assert!(crate::parser::IdentifiedCustomTypeDeclaration::new(&declaration).is_none());
    }

    #[test]
    fn postfix_access_uses_inferred_element_type_for_typecheck() {
        let source = "let role = mock.test.Source {}\nlet result = split('/', role.arn)[1]";

        check_source(&TypeExpr::String, source)
            .expect("an element of split() is assignable to String");
        check_source(&TypeExpr::Int, source)
            .expect_err("an element of split() is not assignable to Int");
    }

    #[test]
    fn postfix_access_on_known_type_rejects_incompatible_step() {
        let list_with_string_key =
            "let q = mock.test.Source {}\nlet result = split('/', q.identifier)['key']";
        let field_on_string = "let q = mock.test.Source {}\nlet result = upper(q.identifier).field";

        check_source(&TypeExpr::String, list_with_string_key)
            .expect_err("a string key cannot select from list(String)");
        check_source(&TypeExpr::String, field_on_string)
            .expect_err("a String does not expose fields");
    }

    fn all_type_shapes() -> Vec<TypeExpr> {
        vec![
            TypeExpr::String,
            TypeExpr::Bool,
            TypeExpr::Int,
            TypeExpr::Float,
            TypeExpr::Duration,
            crate::parser::bare_type_for_test("ipv4_address".to_string()),
            TypeExpr::List(Box::new(TypeExpr::String)),
            TypeExpr::Map(Box::new(TypeExpr::String)),
            TypeExpr::Ref(ResourceTypePath::new("aws", "vpc")),
            TypeExpr::DottedUnresolved(ResourceTypePath::new("aws", "VpcId")),
            TypeExpr::SchemaType {
                owned: crate::parser::OwnedTypeIdentity::provider(
                    "aws",
                    TypeIdentity::from_schema_type("aws", "ec2", "VpcId"),
                    crate::schema::RefinedScalarKind::String,
                )
                .unbounded_witness_for_test(),
            },
            TypeExpr::Struct {
                fields: vec![("name".to_string(), TypeExpr::String)],
            },
            TypeExpr::StringLiteral("dev".to_string()),
            TypeExpr::Union(vec![
                TypeExpr::StringLiteral("dev".to_string()),
                TypeExpr::StringLiteral("prod".to_string()),
            ]),
        ]
    }

    #[test]
    fn providerless_unloaded_annotation_defers_while_strict_check_requires_providers() {
        let expected = crate::parser::bare_type_for_test("account_id".to_string());
        let value = string("account-123");
        let config = ProviderContext::new(crate::EnvironmentSnapshot::empty());

        let unloaded = check_type_expr_value_inner(
            &expected,
            &value,
            TypecheckProviderContext::for_parser(&config),
            crate::parser::retained::value_dependent_judgement_for_test()
                .ordinary()
                .unwrap(),
        )
        .require_provider_schemas();
        let providerless = check_type_expr_value_providerless(
            &expected,
            &value,
            &config,
            crate::parser::retained::value_dependent_judgement_for_test()
                .ordinary()
                .unwrap(),
        );

        assert!(matches!(unloaded,
            Err(TypeExprValueError::CustomTypeValidation { error, .. })
                if matches!(*error, crate::parser::CustomTypeValidationError::ProvidersNotLoaded)
        ));
        assert!(matches!(
            providerless,
            TypeExprValueCheck::Deferred(TypeExprValueDeferral {
                reason: crate::parser::CustomTypeValidationError::ProvidersNotLoaded,
                ..
            })
        ));
    }

    fn account_id_schema_type() -> TypeExpr {
        TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                "mock",
                TypeIdentity::bare("AccountId"),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        }
    }

    fn providerless_check(expected: &TypeExpr, value: &Value) -> Result<(), TypeExprValueError> {
        crate::validation::deferred_types::with_session_for_test(
            &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
            |session| {
                TypecheckProviderContext::for_session(session).check(
                    expected,
                    value,
                    crate::parser::retained::value_dependent_judgement_for_test()
                        .ordinary()
                        .unwrap(),
                )
            },
        )
    }

    #[test]
    fn providerless_list_with_provider_leaf_still_rejects_non_list_shape() {
        let expected = TypeExpr::List(Box::new(crate::parser::bare_type_for_test(
            "account_id".to_string(),
        )));

        let result = providerless_check(&expected, &string("account-123"));

        assert!(
            matches!(result, Err(TypeExprValueError::Mismatch { .. })),
            "the list shape must be checked before the unavailable provider leaf: {result:?}"
        );
    }

    #[test]
    fn providerless_struct_with_provider_leaf_still_rejects_builtin_sibling() {
        let expected = TypeExpr::Struct {
            fields: vec![
                ("name".to_string(), TypeExpr::String),
                ("id".to_string(), account_id_schema_type()),
            ],
        };
        let value = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("name".to_string(), Value::Concrete(ConcreteValue::Int(7))),
            ("id".to_string(), string("account-123")),
        ])));

        let result = providerless_check(&expected, &value);

        assert!(
            matches!(result, Err(TypeExprValueError::Mismatch { .. })),
            "the built-in sibling must be checked before the unavailable provider leaf: {result:?}"
        );
    }

    #[test]
    fn providerless_correct_structure_accepts_uncheckable_provider_leaf() {
        let expected = TypeExpr::Struct {
            fields: vec![
                ("name".to_string(), TypeExpr::String),
                ("id".to_string(), account_id_schema_type()),
            ],
        };
        let value = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("name".to_string(), string("production")),
            ("id".to_string(), string("account-123")),
        ])));

        let result = providerless_check(&expected, &value);

        assert!(
            matches!(result, Ok(())),
            "the provider leaf must be skipped after structural checks pass: {result:?}"
        );
    }

    #[test]
    fn concrete_kind_matrix_is_strict_and_widens_int_to_float() {
        let cases = [
            (TypeExpr::String, string("value"), true),
            (
                TypeExpr::String,
                Value::Concrete(ConcreteValue::Int(1)),
                false,
            ),
            (
                TypeExpr::Bool,
                Value::Concrete(ConcreteValue::Bool(true)),
                true,
            ),
            (TypeExpr::Bool, string("true"), false),
            (TypeExpr::Int, Value::Concrete(ConcreteValue::Int(1)), true),
            (
                TypeExpr::Int,
                Value::Concrete(ConcreteValue::Float(crate::finite(1.0))),
                false,
            ),
            (
                TypeExpr::Float,
                Value::Concrete(ConcreteValue::Float(crate::finite(1.0))),
                true,
            ),
            (
                TypeExpr::Float,
                Value::Concrete(ConcreteValue::Int(1)),
                true,
            ),
            (
                TypeExpr::Duration,
                Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(1))),
                true,
            ),
            (TypeExpr::Duration, string("1s"), false),
        ];

        for (expected, value, accepted) in cases {
            assert_eq!(
                check(&expected, &value).is_ok(),
                accepted,
                "expected {expected}, value {value:?}"
            );
        }
    }

    #[test]
    fn literal_union_map_and_string_list_are_checked_recursively() {
        let environment = TypeExpr::Union(vec![
            TypeExpr::StringLiteral("dev".to_string()),
            TypeExpr::StringLiteral("stg".to_string()),
            TypeExpr::StringLiteral("prod".to_string()),
        ]);
        assert!(check(&environment, &string("dev")).is_ok());
        assert_eq!(
            check(&environment, &string("production"))
                .unwrap_err()
                .to_string(),
            "expected 'dev' | 'stg' | 'prod', got string 'production'"
        );

        let map = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("primary".to_string(), string("dev")),
            ("secondary".to_string(), string("production")),
        ])));
        let error = check(&TypeExpr::Map(Box::new(environment.clone())), &map).unwrap_err();
        assert!(matches!(
            error,
            TypeExprValueError::Mismatch { path, expected, .. }
                if path == [TypeExprValuePathSegment::MapKey("secondary".to_string())]
                    && *expected == environment
        ));

        let list = Value::Concrete(ConcreteValue::StringList(vec![
            "dev".into(),
            "production".into(),
        ]));
        let error = check(&TypeExpr::List(Box::new(environment.clone())), &list).unwrap_err();
        assert!(matches!(
            error,
            TypeExprValueError::Mismatch { path, expected, .. }
                if path == [TypeExprValuePathSegment::ListIndex(1)]
                    && *expected == environment
        ));
    }

    #[test]
    fn unresolved_values_follow_the_shared_deferred_policy() {
        let resource_ref = Value::resource_ref("source", "value", Vec::new());
        let function = Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::upper,
            args: Vec::new(),
            source_line: (0).into(),
        });
        let unknown = Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            crate::resource::PendingReRead::not_found(),
        )));
        let untyped_binding = Value::Deferred(DeferredValue::BindingRef {
            binding: "outside".into(),
        });

        for expected in all_type_shapes() {
            for value in [&function, &unknown, &untyped_binding] {
                assert!(
                    check(&expected, value).is_ok(),
                    "{value:?} should defer for {expected}"
                );
            }
        }

        for expected in [
            TypeExpr::String,
            TypeExpr::Bool,
            TypeExpr::Int,
            TypeExpr::Float,
            TypeExpr::Duration,
            crate::parser::bare_type_for_test("ipv4_address".to_string()),
            TypeExpr::List(Box::new(TypeExpr::String)),
            TypeExpr::Map(Box::new(TypeExpr::String)),
            TypeExpr::DottedUnresolved(ResourceTypePath::new("aws", "VpcId")),
            TypeExpr::SchemaType {
                owned: crate::parser::OwnedTypeIdentity::provider(
                    "aws",
                    TypeIdentity::from_schema_type("aws", "ec2", "VpcId"),
                    crate::schema::RefinedScalarKind::String,
                )
                .unbounded_witness_for_test(),
            },
            TypeExpr::Struct { fields: Vec::new() },
        ] {
            assert!(
                check(&expected, &resource_ref).is_ok(),
                "resource reference should defer for {expected}"
            );
        }
        assert!(
            check(
                &TypeExpr::Ref(ResourceTypePath::new("aws", "vpc")),
                &resource_ref,
            )
            .is_err(),
            "a runtime resource reference is not a structural resource handle"
        );
        assert!(check(&TypeExpr::StringLiteral("dev".to_string()), &resource_ref).is_err());
        assert!(
            check(
                &TypeExpr::Union(vec![
                    TypeExpr::StringLiteral("dev".to_string()),
                    TypeExpr::StringLiteral("prod".to_string()),
                ]),
                &resource_ref,
            )
            .is_err()
        );
        assert!(
            check(
                &TypeExpr::Union(vec![
                    TypeExpr::StringLiteral("dev".to_string()),
                    TypeExpr::String,
                ]),
                &resource_ref,
            )
            .is_ok()
        );

        let interpolation = "let q = mock.test.Source {}\nlet result = \"value${q.identifier}\"";
        for expected in [
            TypeExpr::String,
            crate::parser::bare_type_for_test("ipv4_address".to_string()),
            TypeExpr::DottedUnresolved(ResourceTypePath::new("aws", "VpcId")),
            TypeExpr::SchemaType {
                owned: crate::parser::OwnedTypeIdentity::provider(
                    "aws",
                    TypeIdentity::from_schema_type("aws", "ec2", "VpcId"),
                    crate::schema::RefinedScalarKind::String,
                )
                .unbounded_witness_for_test(),
            },
            TypeExpr::Union(vec![
                TypeExpr::StringLiteral("dev".to_string()),
                TypeExpr::String,
            ]),
        ] {
            assert!(check_source(&expected, interpolation).is_ok(), "{expected}");
        }
        for expected in [
            TypeExpr::Bool,
            TypeExpr::Int,
            TypeExpr::Float,
            TypeExpr::Duration,
            TypeExpr::List(Box::new(TypeExpr::String)),
            TypeExpr::Map(Box::new(TypeExpr::String)),
            TypeExpr::Struct { fields: Vec::new() },
            TypeExpr::StringLiteral("dev".to_string()),
            TypeExpr::Union(vec![
                TypeExpr::StringLiteral("dev".to_string()),
                TypeExpr::StringLiteral("prod".to_string()),
            ]),
        ] {
            assert!(
                check_source(&expected, interpolation).is_err(),
                "{expected}"
            );
        }
    }

    #[test]
    fn schema_identity_values_validate_but_handle_and_unresolved_types_reject_values() {
        let identity = TypeIdentity::from_schema_type("test", "network", "Id");
        let schema_type = TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                "test",
                identity.clone(),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };
        let checked_identity = identity.clone();
        let config = ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                std::collections::HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                    "test",
                    identity.clone(),
                    crate::schema::RefinedScalarKind::String,
                )]),
                Box::new(move |target, value| {
                    if target.identity() != &checked_identity {
                        return Ok(());
                    }
                    let text = match value {
                        crate::resource::ExpandedValue::Concrete(
                            crate::resource::ExpandedConcreteValue::String(value),
                        ) => value.expose_plaintext(),
                        crate::resource::ExpandedValue::Concrete(
                            crate::resource::ExpandedConcreteValue::EnumIdentifier(value),
                        ) => value.as_str(),
                        crate::resource::ExpandedValue::Concrete(
                            crate::resource::ExpandedConcreteValue::CanonicalEnum(value),
                        ) => value.api_value(),
                        _ => {
                            return Err(crate::parser::fixture_custom_type_rejection(
                                target,
                                "Expected string",
                            ));
                        }
                    };
                    text.starts_with("net-").then_some(()).ok_or_else(|| {
                        crate::parser::fixture_custom_type_rejection(
                            target,
                            format!("invalid network id: {text}"),
                        )
                    })
                }),
            )
            .with_declarations_for_test(std::collections::BTreeMap::from([(
                "test".into(),
                vec![crate::schema::CompiledAttributeType::enum_(
                    identity.clone(),
                    None,
                    Vec::new(),
                    None,
                    None,
                )],
            )])),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        };

        let invalid = string("wrong");
        let error = check_with_config(&schema_type, &invalid, &config)
            .expect_err("SchemaType must run its provider validator");
        assert!(matches!(
            error,
            TypeExprValueError::CustomTypeValidation {
                error,
                ..
            } if error.to_string().contains("invalid network id")
        ));
        let invalid_shorthand = Value::Concrete(ConcreteValue::enum_identifier("wrong"));
        assert!(matches!(
            check_with_config(&schema_type, &invalid_shorthand, &config),
            Err(TypeExprValueError::CustomTypeValidation {
                error,
                ..
            }) if error.to_string().contains("invalid network id")
        ));

        let raw = Value::Concrete(ConcreteValue::enum_identifier("net-raw"));
        let qualified = Value::Concrete(ConcreteValue::enum_identifier("test.network.Id.net_raw"));
        let canonical = Value::Concrete(ConcreteValue::CanonicalEnum(
            CanonicalEnumValue::new_for_test(identity, "net-canonical"),
        ));
        assert!(
            check_with_config(&schema_type, &raw, &config).is_ok(),
            "raw enum shorthand should be validated by {schema_type}"
        );
        assert!(
            check_with_config(&schema_type, &canonical, &config).is_ok(),
            "canonical enum should satisfy {schema_type}"
        );
        let handle = TypeExpr::Ref(ResourceTypePath::new("test", "network"));
        for value in [&raw, &qualified, &canonical] {
            assert!(
                check_with_config(&handle, value, &config).is_err(),
                "no value representation may satisfy handle type {handle}"
            );
        }
        let identity =
            TypeExpr::DottedUnresolved(ResourceTypePath::new("test", "network.MissingId"));
        for value in [&raw, &qualified, &canonical] {
            assert!(
                check_with_config(&identity, value, &config).is_err(),
                "unresolved dotted types must be resolved before value checking: {identity}"
            );
        }
        let dotted = TypeExpr::DottedUnresolved(ResourceTypePath::new("test", "network.Id"));
        assert!(check_with_config(&dotted, &raw, &config).is_ok());
        assert!(check_with_config(&dotted, &canonical, &config).is_ok());
        assert!(
            check_with_config(&dotted, &qualified, &config).is_err(),
            "a loaded custom type must run its validator rather than pass as an unchecked handle"
        );
    }

    #[test]
    fn schema_enum_identifier_reaches_provider_validator_as_api_spelling() {
        use std::sync::{Arc, Mutex};

        let identity = TypeIdentity::new(Some("test"), ["widget"], "Mode");
        let declared_type = crate::schema::CompiledAttributeType::enum_(
            identity.clone(),
            Some(vec!["API_VALUE".to_string()]),
            vec![("API_VALUE".to_string(), "dsl_value".to_string())],
            None,
            None,
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_by_validator = Arc::clone(&seen);
        let declaration = declared_type.clone();
        let config = ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                Default::default(),
                Box::new(move |target, value| {
                    let canonical =
                        crate::provider::canonicalize_custom_type_value(&declaration, value)
                            .map_err(|error| {
                                crate::parser::fixture_invalid_custom_type_value(
                                    target,
                                    error.into_type_error(),
                                )
                            })?
                            .expect("concrete enum value must canonicalize");
                    seen_by_validator
                        .lock()
                        .unwrap()
                        .push(canonical.to_string());
                    Ok(())
                }),
            )
            .with_declarations_for_test(std::collections::BTreeMap::from([(
                "test".into(),
                vec![declared_type.clone()],
            )])),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        };
        let schema_type = TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                "test",
                identity.clone(),
                crate::schema::RefinedScalarKind::String,
            )
            .unbounded_witness_for_test(),
        };
        for value in [
            Value::Concrete(ConcreteValue::enum_identifier("test.widget.Mode.dsl_value")),
            Value::Concrete(ConcreteValue::CanonicalEnum(
                CanonicalEnumValue::new_for_test(identity, "API_VALUE"),
            )),
        ] {
            check_with_config(&schema_type, &value, &config)
                .expect("raw and canonical declared enum members must validate");
        }

        assert_eq!(*seen.lock().unwrap(), ["API_VALUE", "API_VALUE"]);
    }

    #[test]
    fn positive_int_type_expression_validates_numeric_values() {
        let config = ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                Default::default(),
                Box::new(|target, value| {
                    if target.identity().kind == "PositiveInt"
                        && matches!(
                            value,
                            crate::resource::ExpandedValue::Concrete(
                                crate::resource::ExpandedConcreteValue::Int(value)
                            ) if *value > 0
                        )
                    {
                        Ok(())
                    } else {
                        Err(crate::parser::fixture_custom_type_rejection(
                            target,
                            "expected a positive integer",
                        ))
                    }
                }),
            ),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        };

        for expected in [
            crate::parser::bare_type_for_test("positive_int".to_string()),
            TypeExpr::SchemaType {
                owned: crate::parser::OwnedTypeIdentity::provider(
                    "test",
                    TypeIdentity::from_schema_type("test", "widget", "PositiveInt"),
                    crate::schema::RefinedScalarKind::Int,
                )
                .unbounded_witness_for_test(),
            },
        ] {
            check_with_config(&expected, &Value::Concrete(ConcreteValue::Int(1)), &config)
                .expect("PositiveInt must accept 1 as an integer value");
            assert!(
                check_with_config(&expected, &Value::Concrete(ConcreteValue::Int(0)), &config,)
                    .is_err(),
                "PositiveInt must reject zero through {expected}"
            );
        }
    }

    #[test]
    fn native_refined_int_typecheck_preserves_the_integer_value() {
        use crate::schema::legacy_validator;

        fn schema(identity: TypeIdentity, accepted: i64) -> crate::schema::ValidatedResourceSchema {
            PatternResourceSchema::new(format!("test.number_{accepted}"))
                .attribute(
                    PatternAttributeSchema::optional(
                        "value",
                        PatternAttributeType::refined_int_with_validator(
                            identity,
                            None,
                            legacy_validator(move |value| match value {
                                crate::resource::ExpandedValue::Concrete(
                                    crate::resource::ExpandedConcreteValue::Int(value),
                                ) if *value == accepted => Ok(()),
                                crate::resource::ExpandedValue::Concrete(
                                    crate::resource::ExpandedConcreteValue::Int(value),
                                ) => Err((format!("expected {accepted}, got {value}")).into()),
                                _ => Err(("Expected integer".to_string()).into()),
                            }),
                        ),
                    )
                    .build(),
                )
                .validate()
                .expect("test schema must validate")
        }

        let identity = TypeIdentity::from_schema_type("one", "number", "X");
        let schema = schema(identity.clone(), 5);
        let declaration = schema
            .parts()
            .attributes
            .get("value")
            .expect("value declaration")
            .attr_type()
            .clone();
        let config = ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                std::collections::HashSet::from([crate::parser::OwnedTypeIdentity::provider(
                    "one",
                    identity.clone(),
                    crate::schema::RefinedScalarKind::Int,
                )]),
                Box::new(move |target, value| {
                    declaration
                        .validate_identified_scalar_value(
                            &(value)
                                .knowledge(
                                    &crate::resource::knowledge::KnowledgeContext::validation(),
                                )
                                .map(|proof| proof.into_classification())
                                .unwrap()
                                .into_known()
                                .unwrap(),
                        )
                        .map_err(|error| {
                            crate::parser::fixture_invalid_custom_type_value(target, error)
                        })
                }),
            ),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        };
        let ty = |provider: &str| TypeExpr::SchemaType {
            owned: crate::parser::OwnedTypeIdentity::provider(
                provider,
                identity.clone(),
                crate::schema::RefinedScalarKind::Int,
            )
            .unbounded_witness_for_test(),
        };

        check_with_config(&ty("one"), &Value::Concrete(ConcreteValue::Int(5)), &config)
            .expect("owner one must run its typed validator");
        assert!(
            check_with_config(&ty("one"), &Value::Concrete(ConcreteValue::Int(7)), &config,)
                .is_err()
        );
    }

    #[test]
    fn enum_typed_module_and_function_string_reaches_validator_as_api_spelling() {
        use std::sync::{Arc, Mutex};

        let bare_identity = TypeIdentity::bare("Mode");
        let schema_identity = TypeIdentity::new(Some("test"), ["widget"], "Mode");
        let enum_type = |identity| {
            crate::schema::CompiledAttributeType::enum_(
                identity,
                Some(vec!["Enabled".to_string(), "Disabled".to_string()]),
                vec![("Enabled".to_string(), "enabled".to_string())],
                None,
                None,
            )
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_by_validator = Arc::clone(&seen);
        let bare_declaration = enum_type(bare_identity.clone());
        let schema_declaration = enum_type(schema_identity.clone());
        let config = ProviderContext {
            custom_types: crate::parser::ProviderCustomTypes::loaded(
                std::collections::HashSet::from([
                    crate::parser::OwnedTypeIdentity::provider(
                        "bare-provider",
                        bare_identity.clone(),
                        crate::schema::RefinedScalarKind::String,
                    ),
                    crate::parser::OwnedTypeIdentity::provider(
                        "test",
                        schema_identity.clone(),
                        crate::schema::RefinedScalarKind::String,
                    ),
                ]),
                Box::new(move |target, value| {
                    let owned = match target {
                        crate::parser::CustomTypeValidationTarget::Annotation(owned) => owned,
                        crate::parser::CustomTypeValidationTarget::Declaration { .. } => {
                            return Err(crate::parser::fixture_custom_type_rejection(
                                target,
                                "expected an annotation target",
                            ));
                        }
                    };
                    let owner = owned
                        .provider_names()
                        .next()
                        .expect("fixture annotation has one owner");
                    let declaration = match owner {
                        "bare-provider" => &bare_declaration,
                        "test" => &schema_declaration,
                        owner => {
                            return Err(crate::parser::fixture_custom_type_rejection(
                                target,
                                format!("unexpected owner {owner:?}"),
                            ));
                        }
                    };
                    let canonical =
                        crate::provider::canonicalize_custom_type_value(declaration, value)
                            .map_err(|error| {
                                crate::parser::fixture_invalid_custom_type_value(
                                    target,
                                    error.into_type_error(),
                                )
                            })?
                            .expect("concrete enum value must canonicalize");
                    seen_by_validator.lock().unwrap().push((
                        owner.to_string(),
                        owned.identity().to_string(),
                        canonical.to_string(),
                    ));
                    Ok(())
                }),
            ),
            ..crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty())
        };
        let value = Value::Concrete(ConcreteValue::String("enabled".into()));

        for expected in [
            TypeExpr::SchemaType {
                owned: crate::parser::OwnedTypeIdentity::provider(
                    "bare-provider",
                    bare_identity,
                    crate::schema::RefinedScalarKind::String,
                )
                .unbounded_witness_for_test(),
            },
            TypeExpr::SchemaType {
                owned: crate::parser::OwnedTypeIdentity::provider(
                    "test",
                    schema_identity.clone(),
                    crate::schema::RefinedScalarKind::String,
                )
                .unbounded_witness_for_test(),
            },
        ] {
            check_with_config(&expected, &value, &config)
                .expect("enum-typed string must resolve through state-text spelling");
        }

        assert_eq!(
            *seen.lock().unwrap(),
            [
                (
                    "bare-provider".to_string(),
                    "Mode".to_string(),
                    "Enabled".to_string(),
                ),
                (
                    "test".to_string(),
                    "test.widget.Mode".to_string(),
                    "Enabled".to_string(),
                ),
            ]
        );
    }

    #[test]
    fn enum_kinds_and_custom_validators_keep_their_distinct_shapes() {
        let raw = Value::Concrete(ConcreteValue::enum_identifier("192.168.1.1"));
        let bare = Value::Concrete(ConcreteValue::enum_identifier("production"));
        let qualified =
            Value::Concrete(ConcreteValue::enum_identifier("aws.Environment.production"));
        let canonical = Value::Concrete(ConcreteValue::CanonicalEnum(
            CanonicalEnumValue::new_for_test(TypeIdentity::bare("Address"), "192.168.1.1"),
        ));
        assert!(check(&TypeExpr::String, &bare).is_err());
        assert!(check(&TypeExpr::StringLiteral("production".to_string()), &bare,).is_err());
        assert!(check(&TypeExpr::String, &qualified).is_ok());
        assert!(check(&TypeExpr::String, &canonical).is_ok());
        assert!(
            check(
                &crate::parser::bare_type_for_test("ipv4_address".to_string()),
                &raw
            )
            .is_ok()
        );
        assert!(
            check(
                &crate::parser::bare_type_for_test("ipv4_address".to_string()),
                &canonical,
            )
            .is_err()
        );
    }

    #[test]
    fn nested_custom_validator_errors_carry_root_to_leaf_paths() {
        let invalid = string("not-an-address");
        let list = Value::Concrete(ConcreteValue::List(vec![
            string("192.0.2.1"),
            invalid.clone(),
        ]));
        let error = check(
            &TypeExpr::List(Box::new(crate::parser::bare_type_for_test(
                "ipv4_address".to_string(),
            ))),
            &list,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            TypeExprValueError::Mismatch {
                path,
                validator_message: Some(_),
                ..
            } if path == [TypeExprValuePathSegment::ListIndex(1)]
        ));

        let map = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "secondary".to_string(),
            invalid.clone(),
        )])));
        let error = check(
            &TypeExpr::Map(Box::new(crate::parser::bare_type_for_test(
                "ipv4_address".to_string(),
            ))),
            &map,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            TypeExprValueError::Mismatch { path, .. }
                if path == [TypeExprValuePathSegment::MapKey("secondary".to_string())]
        ));

        let value = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "address".to_string(),
            invalid,
        )])));
        let error = check(
            &TypeExpr::Struct {
                fields: vec![(
                    "address".to_string(),
                    crate::parser::bare_type_for_test("ipv4_address".to_string()),
                )],
            },
            &value,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            TypeExprValueError::Mismatch { path, .. }
                if path == [TypeExprValuePathSegment::StructField("address".to_string())]
        ));
    }

    #[test]
    fn struct_shape_errors_are_typed_and_unknown_choice_is_stable() {
        let expected = TypeExpr::Struct {
            fields: vec![
                ("name".to_string(), TypeExpr::String),
                ("count".to_string(), TypeExpr::Int),
            ],
        };
        let missing = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "name".to_string(),
            string("example"),
        )])));
        assert!(matches!(
            check(&expected, &missing),
            Err(TypeExprValueError::MissingStructField {
                field,
                ..
            }) if field == "count"
        ));

        let unknown = Value::Concrete(ConcreteValue::Map(IndexMap::from([
            ("name".to_string(), string("example")),
            ("count".to_string(), Value::Concrete(ConcreteValue::Int(1))),
            ("z_extra".to_string(), string("z")),
            ("a_extra".to_string(), string("a")),
        ])));
        assert!(matches!(
            check(&expected, &unknown),
            Err(TypeExprValueError::UnknownStructField { field, .. }) if field == "a_extra"
        ));

        let nested_expected = TypeExpr::Struct {
            fields: vec![("config".to_string(), expected)],
        };
        let nested_missing = Value::Concrete(ConcreteValue::Map(IndexMap::from([(
            "config".to_string(),
            Value::Concrete(ConcreteValue::Map(IndexMap::new())),
        )])));
        let error = check(&nested_expected, &nested_missing).unwrap_err();
        assert!(matches!(
            &error,
            TypeExprValueError::MissingStructField { path, field, .. }
                if path == &[TypeExprValuePathSegment::StructField("config".to_string())]
                    && field == "name"
        ));
        assert_eq!(
            error.to_string(),
            "at struct field 'config': expected struct, missing field 'name'."
        );
    }

    #[test]
    fn secret_checks_inner_value_without_leaking_validator_text() {
        let plaintext = "secret-invalid-ip-address";
        let secret = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(string(plaintext)),
        ));
        let error = check(
            &crate::parser::bare_type_for_test("ipv4_address".to_string()),
            &secret,
        )
        .unwrap_err();

        assert!(matches!(
            &error,
            TypeExprValueError::Mismatch {
                path,
                actual,
                validator_message: None,
                hint: None,
                ..
            } if path.is_empty() && actual.to_string() == "secret"
        ));
        assert!(!error.to_string().contains(plaintext));

        let bool_error = check(&TypeExpr::Bool, &secret).unwrap_err();
        assert!(matches!(
            bool_error,
            TypeExprValueError::Mismatch {
                path,
                actual,
                validator_message: None,
                hint: None,
                ..
            } if path.is_empty() && actual.to_string() == "secret"
        ));
    }

    #[test]
    fn secret_errors_stop_at_the_secret_boundary() {
        let secret_map = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(ConcreteValue::Map(
                IndexMap::from([("private_key".to_string(), string("not-a-bool"))]),
            ))),
        ));
        let error = check(&TypeExpr::Map(Box::new(TypeExpr::Bool)), &secret_map).unwrap_err();
        assert!(matches!(
            &error,
            TypeExprValueError::Mismatch {
                path,
                actual,
                validator_message: None,
                hint: None,
                ..
            } if path.is_empty() && actual.to_string() == "secret"
        ));
        assert!(!error.to_string().contains("private_key"));

        let secret_struct = Value::Deferred(DeferredValue::Secret(
            crate::resource::SecretPayload::from_observation(Value::Concrete(ConcreteValue::Map(
                IndexMap::new(),
            ))),
        ));
        assert!(matches!(
            check(
                &TypeExpr::Struct {
                    fields: vec![("password".to_string(), TypeExpr::String)],
                },
                &secret_struct,
            ),
            Err(TypeExprValueError::Mismatch {
                path,
                validator_message: None,
                hint: None,
                ..
            }) if path.is_empty()
        ));
    }
}
