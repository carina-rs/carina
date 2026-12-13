//! Equality for checking a value before and after a step on the same tree.
//!
//! Concrete leaves follow `Value::eq`; unknowns compare by reason. Deferred
//! expressions compare variant by variant, ignoring source locations and other
//! diagnostic metadata (`source_line`, `source_file`, `source_expression`, display
//! roots). Function calls compare by name and arguments, ignoring function tables
//! and bodies. `FunctionCall` never equals `Unavailable`, whose reason is compared.
//! Maps ignore insertion order; lists retain it.

use super::{
    AbsoluteBindingAddress, AccessExpr, BindingAddress, ConcreteValue, DeferredValue,
    FunctionArgument, InterpolationPart, NoPlaceholder, StructuralOperand, Value, ValueKind,
};
use indexmap::IndexMap;

#[cfg(test)]
mod tests;

/// A comparison-only view. It cannot expose or convert back to a `Value`, and
/// deliberately has no Debug/Display implementation: it may borrow plaintext.
pub(crate) struct UnchangedSnapshot<
    'a,
    P: ValueKind + Eq = NoPlaceholder,
    B: BindingAddress = AbsoluteBindingAddress,
> {
    root: Root<'a, P, B>,
}

enum Root<'a, P: ValueKind + Eq, B: BindingAddress> {
    Value(&'a Value<P, B>),
    Attributes(&'a IndexMap<String, Value<P, B>>),
}

impl<'a, P: ValueKind + Eq, B: BindingAddress> UnchangedSnapshot<'a, P, B> {
    pub(crate) fn value(value: &'a Value<P, B>) -> Self {
        Self {
            root: Root::Value(value),
        }
    }

    pub(crate) fn attributes(attributes: &'a IndexMap<String, Value<P, B>>) -> Self {
        Self {
            root: Root::Attributes(attributes),
        }
    }
}

impl<P: ValueKind + Eq, B: BindingAddress> PartialEq for UnchangedSnapshot<'_, P, B> {
    fn eq(&self, other: &Self) -> bool {
        match (&self.root, &other.root) {
            (Root::Value(a), Root::Value(b)) => same_value(a, b),
            (Root::Attributes(a), Root::Attributes(b)) => same_map(a, b),
            (Root::Value(_), Root::Attributes(_)) | (Root::Attributes(_), Root::Value(_)) => false,
        }
    }
}

impl<P: ValueKind + Eq, B: BindingAddress> Eq for UnchangedSnapshot<'_, P, B> {}

fn same_slice<T>(a: &[T], b: &[T], compare: impl Fn(&T, &T) -> bool) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| compare(a, b))
}

fn same_option<T>(a: &Option<T>, b: &Option<T>, compare: impl Fn(&T, &T) -> bool) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => compare(a, b),
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

fn same_map<P: ValueKind + Eq, B: BindingAddress>(
    a: &IndexMap<String, Value<P, B>>,
    b: &IndexMap<String, Value<P, B>>,
) -> bool {
    a.len() == b.len()
        && a.iter()
            .all(|(key, a)| b.get(key).is_some_and(|b| same_value(a, b)))
}

fn same_value<P: ValueKind + Eq, B: BindingAddress>(a: &Value<P, B>, b: &Value<P, B>) -> bool {
    match a {
        Value::Reference(never) => match *P::no_reference_payload(never) {},
        Value::Conversion(never) => match *P::no_conversion_payload(never) {},
        Value::Concrete(a) => {
            let Value::Concrete(b) = b else { return false };
            same_concrete(a, b)
        }
        Value::Deferred(a) => {
            let Value::Deferred(b) = b else { return false };
            same_deferred(a, b)
        }
    }
}

fn same_concrete<P: ValueKind + Eq, B: BindingAddress>(
    a: &ConcreteValue<P, B>,
    b: &ConcreteValue<P, B>,
) -> bool {
    match a {
        ConcreteValue::String(a) => match b {
            ConcreteValue::String(b) => a == b,
            ConcreteValue::EnumIdentifier(b) => a == b.as_str(),
            ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_)
            | ConcreteValue::List(_)
            | ConcreteValue::Map(_) => false,
        },
        ConcreteValue::EnumIdentifier(a) => match b {
            ConcreteValue::String(b) => a.as_str() == b,
            ConcreteValue::EnumIdentifier(b) => a == b,
            ConcreteValue::CanonicalEnum(_)
            | ConcreteValue::Int(_)
            | ConcreteValue::Float(_)
            | ConcreteValue::Bool(_)
            | ConcreteValue::Duration(_)
            | ConcreteValue::StringList(_)
            | ConcreteValue::List(_)
            | ConcreteValue::Map(_) => false,
        },
        ConcreteValue::CanonicalEnum(a) => {
            let ConcreteValue::CanonicalEnum(b) = b else {
                return false;
            };
            a == b
        }
        ConcreteValue::Int(a) => {
            let ConcreteValue::Int(b) = b else {
                return false;
            };
            a == b
        }
        ConcreteValue::Float(a) => {
            let ConcreteValue::Float(b) = b else {
                return false;
            };
            a == b
        }
        ConcreteValue::Bool(a) => {
            let ConcreteValue::Bool(b) = b else {
                return false;
            };
            a == b
        }
        ConcreteValue::Duration(a) => {
            let ConcreteValue::Duration(b) = b else {
                return false;
            };
            a == b
        }
        ConcreteValue::StringList(a) => {
            let ConcreteValue::StringList(b) = b else {
                return false;
            };
            a == b
        }
        ConcreteValue::List(a) => {
            let ConcreteValue::List(b) = b else {
                return false;
            };
            same_slice(a, b, same_value)
        }
        ConcreteValue::Map(a) => {
            let ConcreteValue::Map(b) = b else {
                return false;
            };
            same_map(a, b)
        }
    }
}

fn same_deferred<P: ValueKind + Eq, B: BindingAddress>(
    a: &DeferredValue<P, B>,
    b: &DeferredValue<P, B>,
) -> bool {
    match a {
        DeferredValue::Unknown(a) => {
            let DeferredValue::Unknown(b) = b else {
                return false;
            };
            a == b
        }
        DeferredValue::Placeholder(a) => {
            let DeferredValue::Placeholder(b) = b else {
                return false;
            };
            a.parser_token_eq(b) || a == b
        }
        DeferredValue::ResourceRef { path: a } => {
            let DeferredValue::ResourceRef { path: b } = b else {
                return false;
            };
            a == b
        }
        DeferredValue::BindingRef { binding: a } => {
            let DeferredValue::BindingRef { binding: b } = b else {
                return false;
            };
            a == b
        }
        DeferredValue::Coalesce {
            value: a,
            default: ad,
        } => {
            let DeferredValue::Coalesce {
                value: b,
                default: bd,
            } = b
            else {
                return false;
            };
            same_value(a, b) && same_value(ad, bd)
        }
        DeferredValue::IntegerArithmetic(a) => {
            let DeferredValue::IntegerArithmetic(b) = b else {
                return false;
            };
            a.op() == b.op() && same_value(a.lhs(), b.lhs()) && same_value(a.rhs(), b.rhs())
        }
        DeferredValue::Interpolation(a) => {
            let DeferredValue::Interpolation(b) = b else {
                return false;
            };
            same_slice(a, b, |a, b| match a {
                InterpolationPart::Literal(a) => {
                    let InterpolationPart::Literal(b) = b else {
                        return false;
                    };
                    a == b
                }
                InterpolationPart::Expr(a) => {
                    let InterpolationPart::Expr(b) = b else {
                        return false;
                    };
                    same_value(a, b)
                }
            })
        }
        DeferredValue::FunctionCall {
            name: a,
            args: aa,
            source_line: _,
        } => {
            let DeferredValue::FunctionCall {
                name: b,
                args: ba,
                source_line: _,
            } = b
            else {
                return false;
            };
            a == b && same_slice(aa, ba, same_argument)
        }
        DeferredValue::Unavailable {
            name: a,
            args: aa,
            reason: ar,
            source_line: _,
        } => {
            let DeferredValue::Unavailable {
                name: b,
                args: ba,
                reason: br,
                source_line: _,
            } = b
            else {
                return false;
            };
            a == b && ar == br && same_slice(aa, ba, same_argument)
        }
        DeferredValue::ResolvedFunctionCall {
            function: a,
            functions: _,
            args: aa,
            source_line: _,
        } => {
            let DeferredValue::ResolvedFunctionCall {
                function: b,
                functions: _,
                args: ba,
                source_line: _,
            } = b
            else {
                return false;
            };
            a.name == b.name && same_slice(aa, ba, same_argument)
        }
        DeferredValue::ModuleIf(a) => {
            let DeferredValue::ModuleIf(b) = b else {
                return false;
            };
            let crate::parser::DeferredValueIf {
                condition: ac,
                then_value: at,
                else_value: ae,
            } = a.as_ref();
            let crate::parser::DeferredValueIf {
                condition: bc,
                then_value: bt,
                else_value: be,
            } = b.as_ref();
            let crate::parser::DeferredIfCondition {
                value: a,
                source_file: _,
                source_line: _,
                source_expression: _,
                node_id: _,
            } = ac;
            let crate::parser::DeferredIfCondition {
                value: b,
                source_file: _,
                source_line: _,
                source_expression: _,
                node_id: _,
            } = bc;
            same_value(a, b) && same_value(at, bt) && same_value(ae, be)
        }
        DeferredValue::Access(AccessExpr {
            base: a,
            step: ast,
            source_line: _,
            display_root: _,
            reference: _,
        }) => {
            let DeferredValue::Access(AccessExpr {
                base: b,
                step: bst,
                source_line: _,
                display_root: _,
                reference: _,
            }) = b
            else {
                return false;
            };
            ast == bst && same_value(a, b)
        }
        DeferredValue::Secret(a) => {
            let DeferredValue::Secret(b) = b else {
                return false;
            };
            same_value(a.expose_plaintext(), b.expose_plaintext())
        }
    }
}

fn same_argument<P: ValueKind + Eq, B: BindingAddress>(
    a: &FunctionArgument<P, B>,
    b: &FunctionArgument<P, B>,
) -> bool {
    let FunctionArgument { operand: a } = a;
    let FunctionArgument { operand: b } = b;
    match a {
        StructuralOperand::Value {
            value: a,
            access_base: ab,
        } => {
            let StructuralOperand::Value {
                value: b,
                access_base: bb,
            } = b
            else {
                return false;
            };
            same_value(a, b) && same_option(ab, bb, same_value)
        }
        StructuralOperand::Handle {
            handle: a,
            access_base: ab,
        } => {
            let StructuralOperand::Handle {
                handle: b,
                access_base: bb,
            } = b
            else {
                return false;
            };
            a == b && same_value(ab, bb)
        }
        StructuralOperand::Parameter {
            name: a,
            access_base: ab,
        } => {
            let StructuralOperand::Parameter {
                name: b,
                access_base: bb,
            } = b
            else {
                return false;
            };
            a == b && same_value(ab, bb)
        }
    }
}
