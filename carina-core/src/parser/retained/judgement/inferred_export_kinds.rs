//! Exact value-kind evidence, separate from inference's lossy TypeExpr projection.
use super::*;
use crate::schema::{AttrTypeKind, CompiledAttributeType};

/// A value kind proven by authored syntax, a declaration, or a schema leaf.
/// There is deliberately no conversion from an inferred `TypeExpr`.
///
/// ```compile_fail,E0423
/// use carina_core::parser::retained::ExactInferredKind;
/// let kind = ExactInferredKind(());
/// ```
///
/// Even a consumer-resolved inference projection cannot mint exact evidence.
/// ```compile_fail,E0277
/// use carina_core::{static_type::ConsumerResolvedType, parser::retained::ExactInferredKind};
/// fn bypass(placeholder: ConsumerResolvedType) -> ExactInferredKind { placeholder.into() }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactInferredKind(Kind);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    String { made: bool },
    Int,
    Float,
    Bool,
    List(Box<Kind>),
    // Field correspondence is not part of this proof. Map and struct share it.
    Object,
}

#[derive(Clone, Copy)]
enum Merge {
    Elements,
    Alternatives,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KindAdmission {
    Fits,
    Mismatch,
    Deferred,
}

impl Kind {
    fn merge(&self, other: &Self, values: Merge) -> Option<Self> {
        Some(match (self, other) {
            (Self::String { made: a }, Self::String { made: b }) => Self::String {
                // A collection contains every element; a choice yields only
                // one alternative, which must itself be proven made.
                made: match values {
                    Merge::Elements => *a || *b,
                    Merge::Alternatives => *a && *b,
                },
            },
            (Self::List(a), Self::List(b)) => Self::List(Box::new(a.merge(b, values)?)),
            (a, b) if a == b => a.clone(),
            _ => return None,
        })
    }

    fn schema(attr: &CompiledAttributeType) -> Option<Self> {
        Some(match attr.kind() {
            AttrTypeKind::String { .. } | AttrTypeKind::Reference { .. } => {
                Self::String { made: false }
            }
            AttrTypeKind::Int { .. } => Self::Int,
            AttrTypeKind::Float { .. } => Self::Float,
            AttrTypeKind::Bool => Self::Bool,
            AttrTypeKind::List { element_type, .. } => {
                Self::List(Box::new(Self::schema(element_type)?))
            }
            AttrTypeKind::Map { .. } | AttrTypeKind::Struct { .. } => Self::Object,
            AttrTypeKind::Enum { .. }
            | AttrTypeKind::Union(_)
            | AttrTypeKind::Ref(_)
            | AttrTypeKind::StringLiteralSet { .. }
            | AttrTypeKind::Duration
            | AttrTypeKind::UnloadedSchemaType(_)
            | AttrTypeKind::ResourceHandle { .. } => return None,
        })
    }

    fn admission(&self, attr: &CompiledAttributeType) -> KindAdmission {
        use KindAdmission::{Deferred, Fits, Mismatch};
        match attr.kind() {
            // These declarations still require their actual value at plan.
            AttrTypeKind::Enum { .. }
            | AttrTypeKind::Union(_)
            | AttrTypeKind::Ref(_)
            | AttrTypeKind::StringLiteralSet { .. }
            | AttrTypeKind::UnloadedSchemaType(_)
            | AttrTypeKind::Duration
            | AttrTypeKind::ResourceHandle { .. } => Deferred,
            AttrTypeKind::String { identity_layer, .. } => match self {
                Self::String { made: true } if identity_layer.binding.identity().is_some() => {
                    Mismatch
                }
                Self::String { .. } => Fits,
                _ => Mismatch,
            },
            AttrTypeKind::Reference { .. } => match self {
                Self::String { made: false } => Fits,
                _ => Mismatch,
            },
            AttrTypeKind::Int { .. } => {
                if matches!(self, Self::Int) {
                    Fits
                } else {
                    Mismatch
                }
            }
            AttrTypeKind::Float { .. } => {
                if matches!(self, Self::Int | Self::Float) {
                    Fits
                } else {
                    Mismatch
                }
            }
            AttrTypeKind::Bool => {
                if matches!(self, Self::Bool) {
                    Fits
                } else {
                    Mismatch
                }
            }
            AttrTypeKind::List { element_type, .. } => match self {
                Self::List(inner) => inner.admission(element_type),
                _ => Mismatch,
            },
            AttrTypeKind::Map { .. } | AttrTypeKind::Struct { .. } => {
                if matches!(self, Self::Object) {
                    Fits
                } else {
                    Mismatch
                }
            }
        }
    }
}

impl ExactInferredKind {
    // Only the recursive expression judge can invoke these minting operations.
    pub(super) fn schema_reference(
        source: &inference::SchemaReferenceEvidence<'_>,
    ) -> Option<Self> {
        Kind::schema(source.kind_declaration()?).map(Self)
    }

    pub(super) fn declaration(
        ty: &TypeExpr,
        config: &crate::parser::ProviderContext,
    ) -> Option<Self> {
        let resolved = crate::validation::resolve_type_expr(ty, config).ok()?;
        let declaration = crate::validation::lift_type_expr(&resolved)?;
        Kind::schema(&declaration).map(Self)
    }

    pub(super) fn alternatives(children: &[JudgedExpr]) -> Option<Self> {
        let mut children = children.iter();
        let mut kind = children.next()?.exact_kind.as_ref()?.0.clone();
        for child in children {
            kind = kind.merge(&child.exact_kind.as_ref()?.0, Merge::Alternatives)?;
        }
        Some(Self(kind))
    }

    pub(in crate::parser::retained) fn conversion_scalar_kind(
        &self,
    ) -> Option<crate::schema::RefinedScalarKind> {
        use crate::schema::RefinedScalarKind as Scalar;
        match self.0 {
            Kind::String { .. } => Some(Scalar::String),
            Kind::Int => Some(Scalar::Int),
            Kind::Float => Some(Scalar::Float),
            Kind::Bool | Kind::List(_) | Kind::Object => None,
        }
    }

    pub(super) fn expression<B: BindingAddress>(
        node: &AuthoredExpr<ParserPlaceholder, B>,
        children: &[JudgedExpr],
        result: &InferredExpr,
        function: Option<&FunctionSignature>,
        config: &crate::parser::ProviderContext,
    ) -> Option<Self> {
        if result.failed() {
            return None;
        }
        let all = || children.iter().all(|child| child.exact_kind.is_some());
        Some(match &node.kind {
            ExprKind::Scalar(ty) => Self(match ty {
                TypeExpr::String | TypeExpr::StringLiteral(_) => Kind::String { made: true },
                TypeExpr::Int => Kind::Int,
                TypeExpr::Float => Kind::Float,
                TypeExpr::Bool => Kind::Bool,
                _ => return None,
            }),
            ExprKind::Parameter(ty) | ExprKind::LoopSlot(ty) => Self::declaration(ty, config)?,
            ExprKind::Interpolation {
                single_reference: true,
            } => result.exact_kind.clone()?,
            // Only inference's passthrough retains a sole reference's evidence.
            // Literal text or multiple parts construct a new String.
            ExprKind::Interpolation { .. } | ExprKind::EmptyInterpolation => {
                Self(Kind::String { made: true })
            }
            ExprKind::List => {
                let mut kinds = children.iter().map(|child| child.exact_kind.as_ref());
                let mut inner = kinds.next()??.0.clone();
                for next in kinds {
                    inner = inner.merge(&next?.0, Merge::Elements)?;
                }
                Self(Kind::List(Box::new(inner)))
            }
            ExprKind::Map(_) if all() => Self(Kind::Object),
            ExprKind::Coalesce => Self(children.first()?.exact_kind.as_ref()?.0.merge(
                &children.get(1)?.exact_kind.as_ref()?.0,
                Merge::Alternatives,
            )?),
            ExprKind::Call(name) if all() => {
                if let Some(signature) = function {
                    return Self::declaration(signature.return_type.as_ref()?, config);
                }
                use crate::builtins::BuiltinResultTyping as R;
                use crate::builtins::{Builtin, BuiltinFunction};
                let builtin = Builtin::from_name(name)?;
                Self(match builtin.result_typing() {
                    R::String => Kind::String { made: false },
                    R::ConstructedString => Kind::String {
                        made: matches!(
                            builtin,
                            Builtin::Function(BuiltinFunction::join | BuiltinFunction::cidr_subnet)
                        ),
                    },
                    R::Int => Kind::Int,
                    R::StringList | R::ConstructedStringList => {
                        Kind::List(Box::new(Kind::String { made: false }))
                    }
                    R::Argument(index) => children.get(index)?.exact_kind.as_ref()?.0.clone(),
                    R::SecretString | R::Any | R::List | R::Map => return None,
                })
            }
            ExprKind::Integer { .. } if all() => Self(Kind::Int),
            ExprKind::Boolean if all() => Self(Kind::Bool),
            ExprKind::If if all() => {
                let condition = node.condition_index()?;
                let mut branches = children.iter().enumerate().filter(|(i, _)| *i != condition);
                let mut kind = branches.next()?.1.exact_kind.as_ref()?.0.clone();
                for (_, branch) in branches {
                    kind = kind.merge(&branch.exact_kind.as_ref()?.0, Merge::Alternatives)?;
                }
                Self(kind)
            }
            ExprKind::Binding { .. }
            | ExprKind::Reference { .. }
            | ExprKind::Access(_)
            | ExprKind::Alias
            | ExprKind::Parens
            | ExprKind::Definition
            | ExprKind::Iterable
            | ExprKind::Sink { .. }
            | ExprKind::Sequence
            | ExprKind::RequireCondition
            | ExprKind::Wait
            | ExprKind::Element => result.exact_kind.clone()?,
            _ => return None,
        })
    }

    pub(crate) fn admission_to_type(
        &self,
        sink: &TypeExpr,
        config: &super::super::super::ProviderContext,
    ) -> Result<KindAdmission, crate::static_type::StaticTypeResolutionError> {
        let sink = crate::validation::resolve_type_expr(sink, config)?;
        Ok(match crate::validation::lift_type_expr(&sink) {
            Some(attr) => self.0.admission(&attr),
            None => KindAdmission::Deferred,
        })
    }

    pub(super) fn admission_to_schema(&self, sink: &CompiledAttributeType) -> KindAdmission {
        self.0.admission(sink)
    }

    pub(super) fn accepts_use(&self, usage: KindUse) -> bool {
        match usage {
            KindUse::Interpolation => !matches!(self.0, Kind::List(_) | Kind::Object),
            KindUse::ListIterable => matches!(self.0, Kind::List(_)),
            KindUse::Iterable => matches!(self.0, Kind::List(_) | Kind::Object),
        }
    }
}

impl std::fmt::Display for ExactInferredKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn kind(value: &Kind, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match value {
                Kind::String { .. } => f.write_str("String"),
                Kind::Int => f.write_str("Int"),
                Kind::Float => f.write_str("Float"),
                Kind::Bool => f.write_str("Bool"),
                Kind::Object => f.write_str("object"),
                Kind::List(inner) => {
                    f.write_str("list(")?;
                    kind(inner, f)?;
                    f.write_str(")")
                }
            }
        }
        kind(&self.0, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KindUse {
    Interpolation,
    ListIterable,
    Iterable,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct InferredKindReference {
    pub(super) kind: ExactInferredKind,
    reference: String,
    location: DeclarationLocation,
}

impl InferredKindReference {
    pub(super) fn location(&self) -> &DeclarationLocation {
        &self.location
    }

    pub(super) fn new(
        kind: &ExactInferredKind,
        binding: &str,
        export: &str,
        location: &DeclarationLocation,
    ) -> Self {
        Self {
            kind: kind.clone(),
            reference: format!("{binding}.{export}"),
            location: location.clone(),
        }
    }
    pub(super) fn mismatch(&self, sink: &TypeExpr) -> InferredUpstreamKindError {
        InferredUpstreamKindError {
            source: self.clone(),
            expectation: Expectation::Assignment {
                expected: sink.to_string(),
                label: None,
                prefix: String::new(),
                function: None,
            },
        }
    }
    pub(super) fn use_error(&self, usage: KindUse) -> Option<InferenceError> {
        (!self.kind.accepts_use(usage)).then(|| InferenceError::InferredUpstreamKind {
            error: Box::new(InferredUpstreamKindError {
                source: self.clone(),
                expectation: Expectation::Use(usage),
            }),
        })
    }
}

/// A kind rejection retains the authored reference through enclosing expressions.
#[derive(Debug, Clone, PartialEq)]
pub struct InferredUpstreamKindError {
    source: InferredKindReference,
    expectation: Expectation,
}
#[derive(Debug, Clone, PartialEq)]
enum Expectation {
    Assignment {
        expected: String,
        label: Option<String>,
        prefix: String,
        function: Option<String>,
    },
    Use(KindUse),
}
impl InferredUpstreamKindError {
    pub(crate) fn location(&self) -> &DeclarationLocation {
        &self.source.location
    }
    pub(crate) fn assignment(mut self, label: &str) -> Self {
        if let Expectation::Assignment { label: slot, .. } = &mut self.expectation {
            *slot = Some(label.into());
        }
        self
    }
    pub(crate) fn boundary(mut self, label: &str, prefix: String) -> Self {
        self = self.assignment(label);
        if let Expectation::Assignment {
            prefix: context, ..
        } = &mut self.expectation
        {
            *context = prefix;
        }
        self
    }
    pub(super) fn function(mut self, context: &str) -> Self {
        if let Expectation::Assignment { function, .. } = &mut self.expectation {
            *function = Some(context.into());
        }
        self
    }
}
impl std::fmt::Display for InferredUpstreamKindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reference = crate::provider_text::DiagnosticText::new(&self.source.reference);
        let actual = &self.source.kind;
        match &self.expectation {
            Expectation::Assignment {
                expected,
                label,
                prefix,
                function,
            } => {
                let expected = crate::provider_text::DiagnosticText::new(expected);
                if let Some(context) = function {
                    return write!(
                        f,
                        "{} is declared as {expected}, but upstream export '{reference}' is inferred as {actual}",
                        crate::provider_text::DiagnosticText::new(context)
                    );
                }
                write!(f, "{}", crate::provider_text::DiagnosticText::new(prefix))?;
                if let Some(label) = label {
                    write!(
                        f,
                        "cannot assign {actual} to '{}': ",
                        crate::provider_text::DiagnosticText::new(label)
                    )?;
                }
                write!(
                    f,
                    "expected {expected}, got {actual} (from {reference}, which is inferred as {actual})"
                )
            }
            Expectation::Use(usage) => {
                let expected = match usage {
                    KindUse::Interpolation => "string interpolation expected scalar value",
                    KindUse::ListIterable => "for binding expected list iterable",
                    KindUse::Iterable => "for binding expected list or object iterable",
                };
                write!(f, "{expected} but {reference} is inferred as {actual}")
            }
        }
    }
}
impl std::error::Error for InferredUpstreamKindError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loop_element_merges_literal_and_schema_kinds_as_alternatives() {
        use crate::schema::{AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry};

        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            ResourceSchema::new("Source")
                .with_def("Text", AttributeType::string())
                .attribute(AttributeSchema::optional("text", AttributeType::string()).build())
                .attribute(AttributeSchema::optional("opaque", AttributeType::ref_("Text")).build())
                .validate()
                .unwrap(),
        );
        let config = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
        for (leaf, exact) in [("text", true), ("opaque", false)] {
            let parsed = crate::parser::parse_and_resolve(&format!(
                "let r = mock.Source {{}}\nfor v in ['a', r.{leaf}] {{ mock.Source {{ text = v }} }}"
            )).unwrap();
            let report = judge_expressions(
                &parsed,
                &schemas,
                &config,
                crate::upstream_exports::UpstreamTypeSource::Unavailable,
            );
            fn element<B: BindingAddress>(
                node: &ExprValue<ParserPlaceholder, B>,
            ) -> Option<&ExprValue<ParserPlaceholder, B>> {
                if matches!(node.authored.kind, ExprKind::Element) {
                    Some(node)
                } else {
                    node.authored.children.iter().find_map(element)
                }
            }
            let node = parsed
                .parser_binding_metadata
                .syntax()
                .expressions()
                .roots()
                .iter()
                .find_map(element)
                .unwrap();
            let judged = report.expression(node.location()).unwrap();
            assert_eq!(
                judged.exact_kind,
                exact.then_some(ExactInferredKind(Kind::String { made: false })),
                "{leaf}: {judged:?}"
            );
        }
    }
}
