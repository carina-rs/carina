use super::*;
use crate::resource::SameContent;
use crate::resource::{
    ApplyTimeUnknown, ParserPlaceholder, PendingPrefixName, PendingReRead, ReReadReason,
};

fn pending(prefix: &str) -> Value {
    Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
        PendingPrefixName::new(prefix.into()),
    )))
}

#[test]
fn unknown_reasons_are_reflexive_and_distinct_without_changing_value_equality() {
    let values = [
        pending("a-"),
        pending("b-"),
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            PendingReRead::not_found(),
        ))),
        Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingReRead(
            PendingReRead::new(ReReadReason::Incomplete {
                detail: "incomplete".into(),
            }),
        ))),
    ];
    for (i, a) in values.iter().enumerate() {
        assert!(
            !crate::resource::DifferEq::differ_eq(&(a), &(&a.clone())),
            "differ equality must remain non-reflexive"
        );
        for (j, b) in values.iter().enumerate() {
            assert_eq!((a).same_content(b), i == j);
        }
    }
}

#[test]
fn maps_ignore_order_at_both_levels_while_lists_keep_positions() {
    let nested = IndexMap::from([
        ("first".into(), pending("a-")),
        ("second".into(), pending("b-")),
    ]);
    let reversed = nested.clone().into_iter().rev().collect();
    let a: IndexMap<String, Value> = IndexMap::from([
        ("tags".into(), Value::Concrete(ConcreteValue::Map(nested))),
        ("name".into(), pending("name-")),
    ]);
    let mut b = IndexMap::from([
        ("name".into(), pending("name-")),
        ("tags".into(), Value::Concrete(ConcreteValue::Map(reversed))),
    ]);
    assert!(a.same_content(&b));
    b.insert("extra".into(), pending("name-"));
    assert!(!a.same_content(&b));
    b.shift_remove("extra");
    b.insert("name".into(), pending("changed-"));
    assert!(!a.same_content(&b));

    let a = Value::Concrete(ConcreteValue::List(vec![pending("a-"), pending("b-")]));
    let b = Value::Concrete(ConcreteValue::List(vec![pending("b-"), pending("a-")]));
    assert!(a.same_content(&a.clone()));
    assert!(!a.same_content(&b));
}

#[test]
fn concrete_leaves_keep_existing_compatibility() {
    use crate::resource::{CanonicalEnumValue, RawEnumIdentifier};
    let leaves: Vec<Value> = vec![
        Value::Concrete(ConcreteValue::String("same".into())),
        Value::Concrete(ConcreteValue::EnumIdentifier(RawEnumIdentifier::parse(
            "same",
        ))),
        Value::Concrete(ConcreteValue::CanonicalEnum(
            CanonicalEnumValue::new_for_test(crate::schema::TypeIdentity::bare("Status"), "same"),
        )),
        Value::Concrete(ConcreteValue::Int(1)),
        Value::Concrete(ConcreteValue::Float(
            carina_provider_protocol::FiniteF64::new(1.0).unwrap(),
        )),
        Value::Concrete(ConcreteValue::Bool(true)),
        Value::Concrete(ConcreteValue::Duration(std::time::Duration::from_secs(1))),
        Value::Concrete(ConcreteValue::StringList(vec!["same".into()])),
        Value::Concrete(ConcreteValue::String("different".into())),
    ];
    for a in &leaves {
        for b in &leaves {
            assert_eq!(
                (a).same_content(b),
                crate::resource::DifferEq::differ_eq(&(a), &(b))
            );
        }
    }
}

fn wrappers(value: Value) -> Vec<Value> {
    use crate::integer_arithmetic::{IntegerOp, IntegerOperatorSpan, ValidatedIntegerExpr};
    vec![
        Value::Deferred(DeferredValue::Coalesce {
            value: Box::new(value.clone()),
            default: Box::new(pending("fallback-")),
        }),
        Value::Deferred(DeferredValue::Interpolation(vec![
            InterpolationPart::Literal("prefix".into()),
            InterpolationPart::Expr(value.clone()),
        ])),
        Value::Deferred(DeferredValue::FunctionCall {
            name: crate::builtins::BuiltinFunction::upper,
            args: vec![value.clone().try_into().unwrap()],
            source_line: 1.into(),
        }),
        Value::Deferred(DeferredValue::Unavailable {
            name: crate::builtins::BuiltinFunction::upper,
            args: vec![value.clone().try_into().unwrap()],
            source_line: 1.into(),
            reason: crate::resource::UnavailableReason::from_builtin_error("failure".into()),
        }),
        Value::Deferred(DeferredValue::Access(AccessExpr {
            base: Box::new(value.clone()),
            step: super::super::PathSegment::Field {
                name: "name".into(),
            },
            source_line: 1,
            display_root: None,
            reference: Default::default(),
        })),
        Value::Deferred(DeferredValue::IntegerArithmetic(
            ValidatedIntegerExpr::from_post_validation(
                value.clone(),
                IntegerOp::Add,
                Value::Concrete(ConcreteValue::Int(1)),
                IntegerOperatorSpan::synthetic(),
            )
            .unwrap(),
        )),
        value.into_secret(),
    ]
}

#[test]
fn unknowns_are_structural_inside_deferred_operands() {
    let wrappers_a = wrappers(pending("a-"));
    let b = wrappers(pending("b-"));
    for (a, b) in wrappers_a.iter().zip(&b) {
        assert!((a).same_content(&a.clone()));
        assert!(!(a).same_content(b));
        assert!(!(b).same_content(a));
    }
    for (i, a) in wrappers_a.iter().enumerate() {
        for (j, b) in wrappers_a.iter().enumerate() {
            assert_eq!((a).same_content(b), i == j);
        }
    }
}

#[test]
fn parser_tokens_module_branches_and_references_are_structural() {
    use crate::resource::RelativeBindingName;
    type Parsed = Value<ParserPlaceholder, RelativeBindingName>;
    let unknown = |prefix: &str| {
        Parsed::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
            PendingPrefixName::new(prefix.into()),
        )))
    };
    let token = Parsed::Deferred(DeferredValue::Placeholder(ParserPlaceholder::FnParam {
        name: "value".into(),
    }));
    assert!(token.same_content(&token.clone()));
    let branch = |prefix: &str| {
        Parsed::Deferred(DeferredValue::ModuleIf(Box::new(
            crate::parser::DeferredValueIf::new(
                crate::parser::DeferredIfCondition::new(token.clone(), "module.crn".into(), 1),
                unknown(prefix),
                unknown("else-"),
            ),
        )))
    };
    assert!(branch("a-").same_content(&branch("a-")));
    assert!(!branch("a-").same_content(&branch("b-")));

    let path = |name: &str| {
        Parsed::Deferred(DeferredValue::ResourceRef {
            path: super::super::AccessPath::new("source", name),
        })
    };
    assert!(path("name").same_content(&path("name")));
    assert!(!path("name").same_content(&path("identifier")));
    let binding = Parsed::Deferred(DeferredValue::BindingRef {
        binding: "source".into(),
    });
    assert!(binding.same_content(&binding.clone()));
    let slot: Value<crate::resource::LoopSlot> =
        Value::Deferred(DeferredValue::Placeholder(crate::resource::LoopSlot::Value));
    assert!(slot.same_content(&slot.clone()));
}

#[test]
fn resolved_function_calls_compare_names_and_arguments_ignoring_definitions() {
    use crate::resource::{PublicValue, RelativeBindingName};
    use std::sync::Arc;
    type Parsed = Value<ParserPlaceholder, RelativeBindingName>;

    let mut parsed = crate::parser::parse_file(
        "fn identity(value: String): String { value }",
        std::path::Path::new("functions.crn"),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let function = parsed.user_functions.shift_remove("identity").unwrap();
    let call = |name: &str, body: &str, argument: &str| {
        let mut function = function.clone();
        function.name = name.into();
        function.body.value =
            PublicValue::admit(Parsed::Concrete(ConcreteValue::String(body.into()))).unwrap();
        Parsed::Deferred(DeferredValue::ResolvedFunctionCall {
            function: Arc::new(function.clone()),
            functions: Arc::new(IndexMap::from([("captured".into(), function)])),
            args: vec![
                Parsed::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
                    PendingPrefixName::new(argument.into()),
                )))
                .try_into()
                .unwrap(),
            ],
            source_line: 1.into(),
        })
    };
    let a = call("identity", "a", "argument-");
    let changed_bodies = call("identity", "b", "argument-");
    let changed_name = call("other", "a", "argument-");
    let changed_argument = call("identity", "a", "changed-");
    assert!(a.same_content(&changed_bodies));
    assert!(!a.same_content(&changed_name));
    assert!(!a.same_content(&changed_argument));
}

#[test]
fn resolved_function_calls_ignore_source_line() {
    use crate::resource::RelativeBindingName;
    use std::sync::Arc;
    type Parsed = Value<ParserPlaceholder, RelativeBindingName>;

    let mut parsed = crate::parser::parse_file(
        "fn identity(value: String): String { value }",
        std::path::Path::new("functions.crn"),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let function = Arc::new(parsed.user_functions.shift_remove("identity").unwrap());
    let call = |source_line: usize| {
        Parsed::Deferred(DeferredValue::ResolvedFunctionCall {
            function: function.clone(),
            functions: Arc::new(IndexMap::new()),
            args: vec![
                Parsed::Concrete(ConcreteValue::String("argument".into()))
                    .try_into()
                    .unwrap(),
            ],
            source_line: source_line.into(),
        })
    };
    assert!(call(1).same_content(&call(2)));
}
