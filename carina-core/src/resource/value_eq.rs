//! Explicit comparisons for values and the types that contain them.
//!
//! Values must name the meaning of a comparison; `==` is unavailable.
//!
//! ```compile_fail,E0369
//! use carina_core::resource::Value;
//! fn compare(a: Value, b: Value) -> bool {
//!     a == b
//! }
//! ```
//!
//! The same restriction applies to types containing values.
//!
//! ```compile_fail,E0369
//! use carina_core::resource::Resource;
//! fn compare(a: Resource, b: Resource) -> bool {
//!     a == b
//! }
//! ```
//!
//! ```compile_fail,E0369
//! use carina_core::resource::PublicValue;
//! fn compare(a: PublicValue, b: PublicValue) -> bool {
//!     a == b
//! }
//! ```

/// Comparison used by the differ: unknown values never compare equal.
pub trait DifferEq {
    fn differ_eq(&self, other: &Self) -> bool;
}

/// Whether contents stayed the same, including the reasons for unknown values.
///
/// Comparing contents returns only a boolean and does not expose plaintext.
pub trait SameContent {
    fn same_content(&self, other: &Self) -> bool;
}

use super::{BindingAddress, ConcreteValue, DeferredValue, Value, ValueKind};

/// `DifferEq` for `Value` preserves the hand-rolled comparison and the one
/// invariant the differ depends on: runtime **unknown values are never equal
/// to anything**, including another unknown value with the same
/// reason. An unresolved value is, by definition, unknown — two
/// independently-unresolved attributes are not the "same value", so a
/// derived `PartialEq` would silently suppress real diffs in
/// `merge_lists_hashed` and `semantically_equal`. The parser-only module
/// argument token is the sole exception: fixed-point directory parsing must
/// be able to recognize the same lexical placeholder across passes, and it is
/// always substituted before values reach the differ. See RFC #2371.
impl<P: ValueKind + PartialEq, B: BindingAddress> DifferEq for Value<P, B> {
    fn differ_eq(&self, other: &Self) -> bool {
        if let (Value::Deferred(left), Value::Deferred(right)) = (self, other)
            && let (Some((left_name, left_args)), Some((right_name, right_args))) = (
                left.as_function_call_parts(),
                right.as_function_call_parts(),
            )
        {
            return left_name == right_name && left_args.differ_eq(right_args);
        }

        match (self, other) {
            (
                Value::Deferred(DeferredValue::ProviderFunction(a)),
                Value::Deferred(DeferredValue::ProviderFunction(b)),
            ) => a.same_operation(b),
            (
                Value::Deferred(DeferredValue::Placeholder(a)),
                Value::Deferred(DeferredValue::Placeholder(b)),
            ) if a.parser_token_eq(b) => true,
            // Constraint: Unknown is never equal to anything.
            (
                Value::Deferred(DeferredValue::ProviderFunction(_) | DeferredValue::Unknown(_)),
                _,
            )
            | (_, Value::Deferred(DeferredValue::Unknown(_)))
            | (Value::Deferred(DeferredValue::Placeholder(_)), _)
            | (_, Value::Deferred(DeferredValue::Placeholder(_))) => false,
            (
                Value::Concrete(ConcreteValue::String(a)),
                Value::Concrete(ConcreteValue::String(b)),
            ) => a == b,
            // Generic value-tree equality keeps same-text compatibility
            // between `EnumIdentifier` and `String`. Enum-sensitive consumers
            // (schema-aware differ paths, rendering, alias resolution) match
            // the variants directly and must not infer enum semantics from a
            // String's text. This equality never strips a namespace or applies
            // an alias. See carina#2986 Phase 5.
            (
                Value::Concrete(ConcreteValue::EnumIdentifier(a)),
                Value::Concrete(ConcreteValue::EnumIdentifier(b)),
            ) => a == b,
            (
                Value::Concrete(ConcreteValue::EnumIdentifier(a)),
                Value::Concrete(ConcreteValue::String(b)),
            ) => a.as_str() == b,
            (
                Value::Concrete(ConcreteValue::String(a)),
                Value::Concrete(ConcreteValue::EnumIdentifier(b)),
            ) => a == b.as_str(),
            (
                Value::Concrete(ConcreteValue::CanonicalEnum(a)),
                Value::Concrete(ConcreteValue::CanonicalEnum(b)),
            ) => a == b,
            (Value::Concrete(ConcreteValue::Int(a)), Value::Concrete(ConcreteValue::Int(b))) => {
                a == b
            }
            (
                Value::Concrete(ConcreteValue::Float(a)),
                Value::Concrete(ConcreteValue::Float(b)),
            ) => a == b,
            (Value::Concrete(ConcreteValue::Bool(a)), Value::Concrete(ConcreteValue::Bool(b))) => {
                a == b
            }
            (
                Value::Concrete(ConcreteValue::Duration(a)),
                Value::Concrete(ConcreteValue::Duration(b)),
            ) => a == b,
            (Value::Concrete(ConcreteValue::List(a)), Value::Concrete(ConcreteValue::List(b))) => {
                a.differ_eq(b)
            }
            (
                Value::Concrete(ConcreteValue::StringList(a)),
                Value::Concrete(ConcreteValue::StringList(b)),
            ) => a == b,
            (Value::Concrete(ConcreteValue::Map(a)), Value::Concrete(ConcreteValue::Map(b))) => {
                a.differ_eq(b)
            }
            (
                Value::Deferred(DeferredValue::ResourceRef { path: a }),
                Value::Deferred(DeferredValue::ResourceRef { path: b }),
            ) => a == b,
            (
                Value::Deferred(DeferredValue::BindingRef { binding: a }),
                Value::Deferred(DeferredValue::BindingRef { binding: b }),
            ) => a == b,
            (
                Value::Deferred(DeferredValue::Coalesce {
                    value: av,
                    default: ad,
                }),
                Value::Deferred(DeferredValue::Coalesce {
                    value: bv,
                    default: bd,
                }),
            ) => av.differ_eq(bv) && ad.differ_eq(bd),
            (
                Value::Deferred(DeferredValue::ModuleIf(a)),
                Value::Deferred(DeferredValue::ModuleIf(b)),
            ) => a.differ_eq(b),
            (
                Value::Deferred(DeferredValue::IntegerArithmetic(a)),
                Value::Deferred(DeferredValue::IntegerArithmetic(b)),
            ) => a.differ_eq(b),
            (
                Value::Deferred(DeferredValue::Interpolation(a)),
                Value::Deferred(DeferredValue::Interpolation(b)),
            ) => a.differ_eq(b),
            (
                Value::Deferred(DeferredValue::ResolvedFunctionCall {
                    function: af,
                    args: aa,
                    source_line: al,
                    functions: _left_functions,
                }),
                Value::Deferred(DeferredValue::ResolvedFunctionCall {
                    function: bf,
                    args: ba,
                    source_line: bl,
                    functions: _right_functions,
                }),
            ) => af.name == bf.name && aa.differ_eq(ba) && al == bl,
            (
                Value::Deferred(DeferredValue::Access(super::AccessExpr {
                    base: a,
                    step: ast,
                    source_line: _left_source_line,
                    display_root: _left_display_root,
                    reference: _left_reference,
                })),
                Value::Deferred(DeferredValue::Access(super::AccessExpr {
                    base: b,
                    step: bst,
                    source_line: _right_source_line,
                    display_root: _right_display_root,
                    reference: _right_reference,
                })),
            ) => a.differ_eq(b) && ast == bst,
            (
                Value::Deferred(DeferredValue::Secret(a)),
                Value::Deferred(DeferredValue::Secret(b)),
            ) => a.differ_eq(b),
            (Value::Concrete(ConcreteValue::String(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::EnumIdentifier(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::CanonicalEnum(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::Int(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::Float(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::Bool(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::Duration(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::List(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::StringList(_left)), _right) => false,
            (Value::Concrete(ConcreteValue::Map(_left)), _right) => false,
            (Value::Deferred(DeferredValue::ModuleIf(_left)), _right) => false,
            (Value::Deferred(DeferredValue::ResourceRef { path: _left }), _right) => false,
            (Value::Deferred(DeferredValue::BindingRef { binding: _left }), _right) => false,
            (
                Value::Deferred(DeferredValue::Coalesce {
                    value: _left_value,
                    default: _left_default,
                }),
                _right,
            ) => false,
            (Value::Deferred(DeferredValue::IntegerArithmetic(_left)), _right) => false,
            (Value::Deferred(DeferredValue::Interpolation(_left)), _right) => false,
            (
                Value::Deferred(DeferredValue::FunctionCall {
                    name: _left_name,
                    args: _left_args,
                    source_line: _left_source_line,
                }),
                _right,
            ) => false,
            (
                Value::Deferred(DeferredValue::Unavailable {
                    name: _left_name,
                    args: _left_args,
                    reason: _left_reason,
                    source_line: _left_source_line,
                }),
                _right,
            ) => false,
            (
                Value::Deferred(DeferredValue::ResolvedFunctionCall {
                    function: _left_function,
                    functions: _left_functions,
                    args: _left_args,
                    source_line: _left_source_line,
                }),
                _right,
            ) => false,
            (Value::Deferred(DeferredValue::Access(_left)), _right) => false,
            (Value::Deferred(DeferredValue::Secret(_left)), _right) => false,
            (Value::Reference(never), _right) => match *P::no_reference_payload(never) {},
            (Value::Conversion(never), _right) => match *P::no_conversion_payload(never) {},
        }
    }
}

impl<P: ValueKind + Eq, B: BindingAddress> SameContent for Value<P, B> {
    fn same_content(&self, other: &Self) -> bool {
        super::unchanged::same_value(self, other)
    }
}

macro_rules! container_comparisons {
    ($trait:ident, $method:ident) => {
        impl<T: $trait> $trait for [T] {
            fn $method(&self, other: &Self) -> bool {
                self.len() == other.len() && self.iter().zip(other).all(|(a, b)| a.$method(b))
            }
        }
        impl<T: $trait> $trait for Vec<T> {
            fn $method(&self, other: &Self) -> bool {
                self.as_slice().$method(other.as_slice())
            }
        }
        impl<T: $trait> $trait for Option<T> {
            fn $method(&self, other: &Self) -> bool {
                match (self, other) {
                    (Some(a), Some(b)) => a.$method(b),
                    (None, None) => true,
                    (Some(_a), None) | (None, Some(_a)) => false,
                }
            }
        }
        impl<T: $trait + ?Sized> $trait for &T {
            fn $method(&self, other: &Self) -> bool {
                (**self).$method(*other)
            }
        }
        impl<K: Eq + std::hash::Hash, V: $trait, S: std::hash::BuildHasher> $trait
            for indexmap::IndexMap<K, V, S>
        {
            fn $method(&self, other: &Self) -> bool {
                self.len() == other.len()
                    && self
                        .iter()
                        .all(|(key, a)| other.get(key).is_some_and(|b| a.$method(b)))
            }
        }
        impl<K: PartialEq, V: $trait> $trait for std::collections::BTreeMap<K, V> {
            fn $method(&self, other: &Self) -> bool {
                self.len() == other.len()
                    && self
                        .iter()
                        .zip(other)
                        .all(|((ak, av), (bk, bv))| ak == bk && av.$method(bv))
            }
        }
    };
}
container_comparisons!(DifferEq, differ_eq);
container_comparisons!(SameContent, same_content);

impl<T: DifferEq + ?Sized> DifferEq for Box<T> {
    fn differ_eq(&self, other: &Self) -> bool {
        self.as_ref().differ_eq(other.as_ref())
    }
}

impl<K: Eq + std::hash::Hash, V: DifferEq, S: std::hash::BuildHasher> DifferEq
    for std::collections::HashMap<K, V, S>
{
    fn differ_eq(&self, other: &Self) -> bool {
        self.len() == other.len()
            && self
                .iter()
                .all(|(key, a)| other.get(key).is_some_and(|b| a.differ_eq(b)))
    }
}

impl<T: DifferEq, E: PartialEq> DifferEq for Result<T, E> {
    fn differ_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Ok(a), Ok(b)) => a.differ_eq(b),
            (Err(a), Err(b)) => a == b,
            (Ok(_a), Err(_b)) | (Err(_b), Ok(_a)) => false,
        }
    }
}

/// Assert that two operands compare equal with [`DifferEq`].
/// Both operands are evaluated once and printed with `Debug` on failure.
#[cfg(any(test, feature = "test-utils"))]
#[macro_export]
macro_rules! assert_differ_eq {
 ($left:expr, $right:expr $(,)?) => {
  match (&$left, &$right) {
   (left, right) => {
    if !$crate::resource::DifferEq::differ_eq(left, right) {
     panic!("assertion `left.differ_eq(right)` failed\n  left: {:?}\n right: {:?}", left, right);
    }
   }
  }
 };
 ($left:expr, $right:expr, $($arg:tt)+) => {
  match (&$left, &$right) {
   (left, right) => {
    if !$crate::resource::DifferEq::differ_eq(left, right) {
     panic!("assertion `left.differ_eq(right)` failed: {}\n  left: {:?}\n right: {:?}", format_args!($($arg)+), left, right);
    }
   }
  }
 };
}

/// Assert that two operands compare unequal with [`DifferEq`].
/// Both operands are evaluated once and printed with `Debug` on failure.
#[cfg(any(test, feature = "test-utils"))]
#[macro_export]
macro_rules! assert_differ_ne {
 ($left:expr, $right:expr $(,)?) => {
  match (&$left, &$right) {
   (left, right) => {
    if $crate::resource::DifferEq::differ_eq(left, right) {
     panic!("assertion `!left.differ_eq(right)` failed\n  left: {:?}\n right: {:?}", left, right);
    }
   }
  }
 };
 ($left:expr, $right:expr, $($arg:tt)+) => {
  match (&$left, &$right) {
   (left, right) => {
    if $crate::resource::DifferEq::differ_eq(left, right) {
     panic!("assertion `!left.differ_eq(right)` failed: {}\n  left: {:?}\n right: {:?}", format_args!($($arg)+), left, right);
    }
   }
  }
 };
}

impl<K: PartialEq, V: DifferEq> DifferEq for (K, V) {
    fn differ_eq(&self, other: &Self) -> bool {
        let (left_key, left_value) = self;
        let (right_key, right_value) = other;
        left_key == right_key && left_value.differ_eq(right_value)
    }
}

impl<T: DifferEq + ?Sized> DifferEq for std::sync::Arc<T> {
    fn differ_eq(&self, other: &Self) -> bool {
        self.as_ref().differ_eq(other.as_ref())
    }
}

#[cfg(test)]
mod parser_tests;

#[cfg(test)]
mod tests {
    use super::{DifferEq, SameContent};
    use crate::resource::{
        ApplyTimeUnknown, ConcreteValue, DeferredValue, ExpandedValue as Value, PendingPrefixName,
    };
    use std::cell::Cell;

    fn pending() -> Value {
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
            PendingPrefixName::new("pending-".into()),
        )))
    }

    #[test]
    fn named_comparisons_distinguish_unchanged_unknowns_from_differ_equality() {
        let value = pending();
        assert!(!value.differ_eq(&value));
        assert!(value.same_content(&value));
        crate::assert_differ_ne!(value.clone(), value, "unknowns remain unequal");
    }

    #[test]
    fn assertion_macros_evaluate_each_operand_once_and_accept_format_arguments() {
        let calls = Cell::new(0);
        let value = || {
            calls.set(calls.get() + 1);
            Value::Concrete(ConcreteValue::Int(7))
        };
        crate::assert_differ_eq!(value(), value(), "comparison {}", 1);
        assert_eq!(calls.get(), 2);
        crate::assert_differ_eq!(value(), value(),);
        assert_eq!(calls.get(), 4);
        crate::assert_differ_ne!(value(), Value::Concrete(ConcreteValue::Int(8)),);
        assert_eq!(calls.get(), 5);
    }

    #[test]
    fn assertion_failures_print_both_operands_and_optional_message() {
        let failure = std::panic::catch_unwind(|| {
            crate::assert_differ_eq!(
                Value::Concrete(ConcreteValue::Int(1)),
                Value::Concrete(ConcreteValue::Int(2)),
                "comparison {}",
                3
            );
        })
        .unwrap_err();
        let message = failure.downcast_ref::<String>().unwrap();
        for expected in ["left:", "right:", "Int(1)", "Int(2)", "comparison 3"] {
            assert!(message.contains(expected), "{message}");
        }
        let failure = std::panic::catch_unwind(|| {
            crate::assert_differ_ne!(
                Value::Concrete(ConcreteValue::Bool(true)),
                Value::Concrete(ConcreteValue::Bool(true))
            );
        })
        .unwrap_err();
        let message = failure.downcast_ref::<String>().unwrap();
        assert!(message.contains("left:"), "{message}");
        assert!(message.contains("right:"), "{message}");
        assert!(message.contains("Bool(true)"), "{message}");
    }
}
