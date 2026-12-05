//! Sealed evidence from authored literals and declarations. The source tokens
//! never escape these producers; callers receive an opaque projection.

pub(crate) mod literal {
    use super::super::{ExprKind, ExprValue};
    use crate::{
        parser::TypeExpr,
        resource::{BindingAddress, ValueKind},
        static_type::SchemaTypeProjection,
    };

    pub(crate) struct Source(TypeExpr);
    impl Source {
        pub(crate) fn into_type(self) -> TypeExpr {
            self.0
        }
    }

    pub(crate) fn project<P: ValueKind, B: BindingAddress>(
        expression: &ExprValue<P, B>,
    ) -> Option<SchemaTypeProjection> {
        let ty = match expression.authored_kind() {
            ExprKind::Scalar(ty) => ty.clone(),
            ExprKind::Interpolation { .. } | ExprKind::EmptyInterpolation => TypeExpr::String,
            ExprKind::Convert { .. }
            | ExprKind::RequireCondition
            | ExprKind::Parameter(_)
            | ExprKind::LoopSlot(_)
            | ExprKind::UntypedParameter
            | ExprKind::Binding { .. }
            | ExprKind::Reference { .. }
            | ExprKind::List
            | ExprKind::Map(_)
            | ExprKind::NestedBlock { .. }
            | ExprKind::Coalesce
            | ExprKind::Secret
            | ExprKind::Call(_)
            | ExprKind::Function { .. }
            | ExprKind::Sequence
            | ExprKind::Access(_)
            | ExprKind::Integer { .. }
            | ExprKind::Alias
            | ExprKind::Parens
            | ExprKind::Definition
            | ExprKind::Element
            | ExprKind::Iterable
            | ExprKind::Resource { .. }
            | ExprKind::Sink { .. }
            | ExprKind::If
            | ExprKind::For { .. }
            | ExprKind::Wait
            | ExprKind::Compose
            | ExprKind::DynamicAccess
            | ExprKind::ModuleCall { .. }
            | ExprKind::Boolean
            | ExprKind::Declaration
            | ExprKind::ConfigurationDeclaration
            | ExprKind::Unsupported(_) => return None,
        };
        Some(SchemaTypeProjection::literal(Source(ty)))
    }
}

pub(crate) mod declared {
    use super::super::{ExprKind, ExprValue, Expressions, FunctionSignature};
    use crate::{
        parser::{ArgumentParameter, TypeExpr},
        resource::{BindingAddress, ValueKind},
        static_type::SchemaTypeProjection,
        validation::inference::{InferenceBinding, InferenceBindings},
    };

    pub(crate) struct Source(TypeExpr);
    impl Source {
        pub(crate) fn into_type(self) -> TypeExpr {
            self.0
        }
    }

    pub(crate) fn argument<P: ValueKind, B: BindingAddress>(
        argument: &ArgumentParameter<TypeExpr, P, B>,
    ) -> SchemaTypeProjection {
        SchemaTypeProjection::declared(Source(argument.static_type.clone()))
    }

    pub(crate) fn parameter<P: ValueKind, B: BindingAddress>(
        expression: &ExprValue<P, B>,
    ) -> Option<SchemaTypeProjection> {
        let ExprKind::Parameter(ty) = expression.authored_kind() else {
            return None;
        };
        Some(SchemaTypeProjection::declared(Source(ty.clone())))
    }

    pub(crate) fn binding<B: BindingAddress>(
        binding: &B,
        expressions: &Expressions<B>,
        bindings: &InferenceBindings,
    ) -> Option<SchemaTypeProjection> {
        let ty = expressions.arguments.get(binding).or_else(|| {
            match bindings.get(binding.as_str()) {
                Some(InferenceBinding::Argument { type_expr }) => Some(type_expr),
                _ => None,
            }
        })?;
        Some(SchemaTypeProjection::declared(Source(ty.clone())))
    }

    pub(crate) fn function_return(signature: &FunctionSignature) -> Option<SchemaTypeProjection> {
        signature
            .return_type
            .as_ref()
            .map(|ty| SchemaTypeProjection::declared(Source(ty.clone())))
    }
}
