//! Parser-side lowering for dependency operands shared by resource directives
//! and waits.

use crate::parser::ParseErrorLeaf;
use pest::iterators::Pair;

use crate::eval_value::{EvalValue, UnexpandedStructuralHandleKind};
use crate::parser::ParsedValue as Value;
use crate::parser::context::{ParseBindingRef, ParseContext};
use crate::parser::{ParseError, Rule, TypeExpr, UnexpandedDependencyOperand};
use crate::resource::{
    AuthoredConcreteValue as ConcreteValue, AuthoredDeferredValue as DeferredValue,
    ParserPlaceholder,
};

fn invalid_operand(line: usize, boundary: &str, actual: impl std::fmt::Display) -> ParseError {
    ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
        line,
        message: format!("{boundary}: expected a managed resource handle; got {actual}",),
    })
}

/// Lower one authored dependency expression without turning a value into an
/// address. Bootstrap-only unresolved dotted argument types remain
/// provisional; every known value type is rejected at this boundary.
pub(in crate::parser) fn parse_dependency_operand(
    expression: Pair<'_, Rule>,
    ctx: &ParseContext<'_>,
    boundary: &str,
) -> Result<UnexpandedDependencyOperand, ParseError> {
    let line = expression.line_col().0;
    match super::super::parse_expression_eval(expression, ctx)? {
        EvalValue::UnexpandedStructuralHandle(handle)
            if matches!(
                handle.kind(),
                UnexpandedStructuralHandleKind::For(_) | UnexpandedStructuralHandleKind::If
            ) =>
        {
            Ok(UnexpandedDependencyOperand::BareBinding(
                handle.canonical_binding().clone(),
            ))
        }
        EvalValue::UnexpandedStructuralHandle(handle) => {
            let Some(handle) = handle.resource_handle() else {
                return Err(invalid_operand(line, boundary, handle.kind().description()));
            };
            Ok(UnexpandedDependencyOperand::Handle(handle))
        }
        EvalValue::ProvisionalReference { binding } => {
            Ok(UnexpandedDependencyOperand::BareBinding(binding))
        }
        EvalValue::InvalidPublic(error) => Err(ParseError::from_resolution(error.into(), line)),
        EvalValue::User(value) => match value.into_value() {
            Value::Deferred(DeferredValue::ResourceRef { path }) if path.segments().is_empty() => {
                Ok(UnexpandedDependencyOperand::AttributeSelection {
                    binding: path.binding_address().clone(),
                    attribute: path.attribute().to_string(),
                })
            }
            Value::Deferred(DeferredValue::BindingRef { binding }) => {
                Ok(UnexpandedDependencyOperand::BareBinding(binding))
            }
            Value::Concrete(ConcreteValue::EnumIdentifier(name)) => Ok(
                UnexpandedDependencyOperand::BareBinding(name.as_str().into()),
            ),
            Value::Deferred(DeferredValue::Placeholder(ParserPlaceholder::ModuleArgument {
                name,
                ..
            })) => match ctx.lookup_binding(&name) {
                ParseBindingRef::Value {
                    declared_type: Some(declared_type),
                    ..
                } => match declared_type.as_ref() {
                    TypeExpr::DottedUnresolved(_) | TypeExpr::UnloadedSchemaType(_) => {
                        Ok(UnexpandedDependencyOperand::BareBinding(name.into()))
                    }
                    TypeExpr::String
                    | TypeExpr::Bool
                    | TypeExpr::Int
                    | TypeExpr::Float
                    | TypeExpr::Duration
                    | TypeExpr::Simple(_)
                    | TypeExpr::List(_)
                    | TypeExpr::Map(_)
                    | TypeExpr::SchemaType { .. }
                    | TypeExpr::Struct { .. }
                    | TypeExpr::StringLiteral(_)
                    | TypeExpr::Union(_) => {
                        Err(invalid_operand(line, boundary, declared_type.as_ref()))
                    }
                    TypeExpr::Ref(_) => unreachable!(
                        "resource-typed module arguments are registered as structural bindings"
                    ),
                },
                ParseBindingRef::Value {
                    declared_type: None,
                    ..
                }
                | ParseBindingRef::Unbound => Err(invalid_operand(line, boundary, "unknown value")),
                ParseBindingRef::Structural(_) => unreachable!(
                    "a structural binding cannot evaluate to a value-shaped module placeholder"
                ),
            },
            value => Err(invalid_operand(
                line,
                boundary,
                crate::validation::typecheck::value_kind_name(&value),
            )),
        },
        EvalValue::DeferredForValue { binding, slot: _ } => {
            Ok(UnexpandedDependencyOperand::BareBinding(binding.into()))
        }
        EvalValue::PendingValue(_)
        | EvalValue::ComputedWithUnexpandedStructuralHandles { .. }
        | EvalValue::Closure { .. } => Err(ParseError::Leaf(ParseErrorLeaf::InvalidExpression {
            line,
            message: format!("{boundary}: expected a managed resource handle"),
        })),
    }
}
