use super::{DifferEq, SameContent};
use crate::eval_value::UnexpandedResourceHandle;
use crate::integer_arithmetic::{IntegerOp, IntegerOperatorSpan};
use crate::parser::{
    ArgumentOrigin, BoundaryExpression, CompareOp, ModuleCallId, MovedAddresses, ParsedExportParam,
    ResourceTypePath, SourceSpan, StateBlock, StateBlockAddress, TypeExpr, ValidateExpr,
    ValidateStringLiteral,
};
use crate::resource::{
    ApplyTimeUnknown, ArgumentValueOrigin, CompositionCall, CompositionCallPath, ConcreteValue,
    DataSource, DeferredValue, DiagnosticSourceSpan, DirectiveExpr, LiveComposition,
    LiveCompositionArgument, LiveCompositionAttribute, LiveCompositionSignature, LoopSlot,
    ModuleSource, ParserPlaceholder, PendingModuleConstraint, PendingPrefixName, PublicValue,
    RelativeBindingName, ResolvedResourceId, Resource, ResourceId, Substituted, Value,
};

type ParserValue = Value<ParserPlaceholder, RelativeBindingName>;
type ParserValidateExpr = ValidateExpr<ParserPlaceholder, RelativeBindingName>;

fn import_location() -> crate::parser::DeclarationLocation {
    let parsed = crate::parser::parse_file(
        "import { to = mock.Widget 'example' id = 'existing' }",
        std::path::Path::new("import.crn"),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap();
    let StateBlock::Import {
        to_location: Some(location),
        ..
    } = &parsed.state_blocks[0]
    else {
        panic!("parsed import has a destination location");
    };
    location.clone()
}

fn loop_value() -> ParserValue {
    // This is the same placeholder installed for the loop variable by for_expr.
    Value::Deferred(DeferredValue::Placeholder(ParserPlaceholder::Loop(
        LoopSlot::Value,
    )))
}

fn bound_argument() -> ParserValidateExpr {
    ValidateExpr::BoundArgument {
        argument: "item".into(),
        operand: "item".into(),
        value: loop_value(),
    }
}

fn literal() -> ValidateStringLiteral {
    serde_json::from_value(serde_json::json!("'message'")).unwrap()
}

fn address(name: &'static str) -> StateBlockAddress {
    StateBlockAddress {
        provider: "mock".into(),
        resource_type: "Widget".into(),
        name: name.into(),
    }
}

#[test]
fn same_content_parser_loop_slots_and_unknowns_are_reflexive_but_differ_eq_is_not() {
    for slot in [LoopSlot::Value, LoopSlot::Key, LoopSlot::Index] {
        let token: ParserValue =
            Value::Deferred(DeferredValue::Placeholder(ParserPlaceholder::Loop(slot)));
        assert!(token.same_content(&token));
        assert!(token.same_content(&token.clone()));
        // Parser tokens stay equal for fixed-point parsing. An apply-time
        // unknown makes the containing tree non-reflexive under DifferEq.
        assert!(token.differ_eq(&token));
        let value: ParserValue = Value::Concrete(ConcreteValue::List(vec![
            token,
            Value::Deferred(DeferredValue::Unknown(ApplyTimeUnknown::PendingPrefixName(
                PendingPrefixName::new("pending-".into()),
            ))),
        ]));
        assert!(value.same_content(&value));
        assert!(value.same_content(&value.clone()));
        assert!(!value.differ_eq(&value));
        assert!(!value.differ_eq(&value.clone()));
    }
    assert!(
        !loop_value().same_content(&Value::Deferred(DeferredValue::Placeholder(
            ParserPlaceholder::Loop(LoopSlot::Index),
        )))
    );
}

#[test]
fn same_content_parser_composites_with_unknowns_are_reflexive_but_differ_eq_is_not() {
    let value: ParserValue = Value::Deferred(DeferredValue::Unknown(
        ApplyTimeUnknown::PendingPrefixName(PendingPrefixName::new("pending-".into())),
    ));
    let mut resource: Resource<ModuleSource, ParserPlaceholder, RelativeBindingName> =
        Resource::new("mock.Widget", "example");
    resource.attributes.insert("name".into(), value.clone());
    let import: StateBlock<ParserPlaceholder, RelativeBindingName> = StateBlock::Import {
        to: address("example"),
        to_location: Some(import_location()),
        id: value.clone(),
    };

    assert!(resource.same_content(&resource));
    assert!(resource.same_content(&resource.clone()));
    assert!(import.same_content(&import));
    assert!(import.same_content(&import.clone()));
    assert!(!value.differ_eq(&value));
    assert!(!value.differ_eq(&value.clone()));
}

#[test]
fn same_content_parser_resource_compares_attributes_and_authored_directives() {
    let mut left: Resource<ModuleSource, ParserPlaceholder, RelativeBindingName> =
        Resource::new("mock.Widget", "example");
    left.attributes.insert("item".into(), loop_value());
    left.attributes
        .insert("enabled".into(), Value::Concrete(ConcreteValue::Bool(true)));
    left.directives.force_delete = Some(DirectiveExpr::new(
        loop_value(),
        DiagnosticSourceSpan::deserialized(),
    ));
    let mut right = left.clone();
    right.attributes.reverse();
    assert!(left.same_content(&left));
    assert!(left.same_content(&right));
    right.directives.force_delete = None;
    assert!(!left.same_content(&right));
    right = left.clone();
    right
        .attributes
        .insert("item".into(), Value::Concrete(ConcreteValue::Int(1)));
    assert!(!left.same_content(&right));
    right = left.clone();
    right.prefixes.insert("name".into(), "prefix-".into());
    assert!(!left.same_content(&right));
    right = left.clone();
    right.quoted_string_attrs.insert("item".into());
    assert!(!left.same_content(&right));
}

#[test]
fn same_content_parser_directive_expression_ignores_source() {
    let left: DirectiveExpr = DirectiveExpr::new(
        loop_value(),
        DiagnosticSourceSpan::authored("module.crn".into(), 1, 1, 1, 5),
    );
    let mut right = left.clone();
    right.source = DiagnosticSourceSpan::authored("other.crn".into(), 2, 1, 2, 5);

    assert!(left.same_content(&left));
    assert!(left.same_content(&left.clone()));
    assert_ne!(
        left.source().authored_location(),
        right.source().authored_location(),
    );
    // Location metadata is ignored, matching the removed derived PartialEq.
    assert!(left.same_content(&right));
}

#[test]
fn same_content_parser_directive_expression_ignores_argument_sources() {
    let left: DirectiveExpr = DirectiveExpr::new(
        loop_value(),
        DiagnosticSourceSpan::authored("module.crn".into(), 1, 1, 1, 5),
    );
    let right = left
        .clone()
        .with_argument_sources([DiagnosticSourceSpan::authored(
            "caller.crn".into(),
            3,
            1,
            3,
            5,
        )]);

    assert!(left.same_content(&left));
    assert!(left.same_content(&left.clone()));
    // Location metadata is ignored, matching the removed derived PartialEq.
    assert!(left.same_content(&right));
}

#[test]
fn same_content_parser_directive_expressions_compare_origin() {
    let left: DirectiveExpr = DirectiveExpr::new(
        loop_value(),
        DiagnosticSourceSpan::authored("module.crn".into(), 1, 1, 1, 5),
    );
    let origin = ArgumentValueOrigin::defaulted(
        "item".into(),
        "module".into(),
        DiagnosticSourceSpan::authored("caller.crn".into(), 3, 1, 3, 10),
        &TypeExpr::Bool,
    );
    let right = left
        .clone()
        .try_substitute::<RelativeBindingName, std::convert::Infallible>(|value| {
            Ok(Substituted::new(value, origin))
        })
        .unwrap();

    assert!(left.same_content(&left));
    assert!(left.same_content(&left.clone()));
    assert!(left.value().same_content(right.value()));
    assert!(!left.same_content(&right));
}

#[test]
fn same_content_parser_data_source_compares_attributes_and_authored_directives() {
    let mut left: DataSource<ModuleSource, ParserPlaceholder, RelativeBindingName> =
        DataSource::new("mock.Lookup", "example");
    left.attributes.insert("item".into(), loop_value());
    left.attributes
        .insert("enabled".into(), Value::Concrete(ConcreteValue::Bool(true)));
    left.directives.create_before_destroy = Some(DirectiveExpr::new(
        loop_value(),
        DiagnosticSourceSpan::deserialized(),
    ));
    let mut right = left.clone();
    right.attributes.reverse();
    assert!(left.same_content(&left));
    assert!(left.same_content(&right));
    right.directives.create_before_destroy = None;
    assert!(!left.same_content(&right));
    right = left.clone();
    right
        .attributes
        .insert("item".into(), Value::Concrete(ConcreteValue::Int(1)));
    assert!(!left.same_content(&right));
    right = left.clone();
    right.binding = Some(RelativeBindingName::new("other"));
    assert!(!left.same_content(&right));
}

#[test]
fn same_content_parser_live_composition_compares_nested_signature_and_ignores_declaration() {
    let declared_type = crate::validation::resolve_consumer_static_type_for_signature(
        &TypeExpr::Bool,
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    );
    let left: LiveComposition<ParserPlaceholder, RelativeBindingName> = LiveComposition {
        id: ResolvedResourceId::new(ResourceId::with_identity("_virtual", "call")),
        signature: LiveCompositionSignature {
            arguments: [(
                "item".into(),
                LiveCompositionArgument::from_value(
                    PublicValue::admit(loop_value()).unwrap(),
                    declared_type.clone(),
                    crate::parser::ArgumentOrigin::Defaulted,
                ),
            )]
            .into(),
            attributes: [(
                "item".into(),
                LiveCompositionAttribute::from_value(
                    PublicValue::admit(loop_value()).unwrap(),
                    None,
                ),
            )]
            .into(),
            pending_constraints: vec![PendingModuleConstraint::require(
                0,
                bound_argument(),
                literal(),
            )],
        },
        binding: Some(RelativeBindingName::new("call")),
        dependency_bindings: Default::default(),
        module_name: "module".into(),
        instance: "call".into(),
        call_path: CompositionCallPath::direct(CompositionCall {
            id: ModuleCallId::test_dummy_in("test.crn"),
            module_name: "module".into(),
            binding: Some(RelativeBindingName::new("call")),
            instance: "call".into(),
            module_source: None,
            module_directory: None,
            loop_origin: None,
        }),
        quoted_string_attrs: Default::default(),
        declaration: Default::default(),
    };
    let mut right = left.clone();
    right.declaration = crate::parser::parse(
        "mock.Widget { enabled = true }",
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .unwrap()
    .resources
    .remove(0)
    .declaration;
    assert!(left.same_content(&left));
    assert!(vec![left.clone()].same_content(&vec![right.clone()]));
    right.signature.arguments.clear();
    assert!(!left.same_content(&right));
    right = left.clone();
    right.signature.attributes.clear();
    assert!(!left.same_content(&right));
    right = left.clone();
    right.signature.arguments.insert(
        "item".into(),
        LiveCompositionArgument::from_value(
            PublicValue::admit(Value::Concrete(ConcreteValue::Bool(true))).unwrap(),
            declared_type,
            crate::parser::ArgumentOrigin::Defaulted,
        ),
    );
    assert!(!left.same_content(&right));
    right = left.clone();
    right.signature.attributes.insert(
        "item".into(),
        LiveCompositionAttribute::from_value(
            PublicValue::admit(Value::Concrete(ConcreteValue::Bool(true))).unwrap(),
            None,
        ),
    );
    assert!(!left.same_content(&right));
    right = left.clone();
    right.signature.pending_constraints[0].expression = ValidateExpr::Bool(false);
    assert!(!left.same_content(&right));
    right = left.clone();
    right.quoted_string_attrs.insert("item".into());
    assert!(!left.same_content(&right));
}

#[test]
fn same_content_parser_live_composition_arguments_compare_metadata() {
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let declared_type =
        crate::validation::resolve_consumer_static_type_for_signature(&TypeExpr::Bool, &context);
    let left = LiveCompositionArgument::from_value(
        PublicValue::admit(loop_value()).unwrap(),
        declared_type.clone(),
        ArgumentOrigin::Defaulted,
    );
    let different_origin = LiveCompositionArgument::from_value(
        PublicValue::admit(loop_value()).unwrap(),
        declared_type,
        ArgumentOrigin::Authored {
            key_span: SourceSpan::dummy(),
            value_span: SourceSpan::dummy(),
        },
    );
    let different_type = LiveCompositionArgument::from_value(
        PublicValue::admit(loop_value()).unwrap(),
        crate::validation::resolve_consumer_static_type_for_signature(&TypeExpr::String, &context),
        ArgumentOrigin::Defaulted,
    );

    assert!(left.same_content(&left));
    assert!(left.same_content(&left.clone()));
    assert!(left.value().same_content(different_origin.value()));
    assert!(!left.same_content(&different_origin));
    assert!(left.value().same_content(different_type.value()));
    assert!(!left.same_content(&different_type));
}

#[test]
fn same_content_parser_state_blocks_compare_values_locations_addresses_and_variants() {
    let blocks: Vec<StateBlock<ParserPlaceholder, RelativeBindingName>> = vec![
        StateBlock::Import {
            to: address("example"),
            to_location: Some(import_location()),
            id: loop_value(),
        },
        StateBlock::Removed {
            from: address("example"),
        },
        StateBlock::Moved {
            addresses: MovedAddresses::new("mock", "Widget", "example", "other"),
        },
    ];
    assert!(blocks.same_content(&blocks.clone()));
    for (i, left) in blocks.iter().enumerate() {
        for (j, right) in blocks.iter().enumerate() {
            assert_eq!(left.same_content(right), i == j);
        }
    }
    let mut different = blocks.clone();
    different[0] = StateBlock::Import {
        to: address("example"),
        to_location: None,
        id: loop_value(),
    };
    assert!(!blocks.same_content(&different));
    different[0] = StateBlock::Import {
        to: address("example"),
        to_location: Some(import_location()),
        id: Value::Concrete(ConcreteValue::Int(1)),
    };
    assert!(!blocks.same_content(&different));
    different = blocks.clone();
    different[1] = StateBlock::Removed {
        from: address("other"),
    };
    assert!(!blocks.same_content(&different));
}

#[test]
fn same_content_parser_export_params_compare_content_and_ignore_source() {
    let left: ParsedExportParam =
        ParsedExportParam::dummy("item".into(), Some(TypeExpr::Bool), Some(loop_value()));
    let mut right = left.clone().with_name_location(
        ModuleCallId::test_dummy_in("other.crn")
            .declaration_location()
            .clone(),
    );
    assert!(left.same_content(&left));
    assert!(vec![left.clone()].same_content(&vec![right.clone()]));
    right.value = None;
    assert!(!left.same_content(&right));
    right = left.clone();
    right.value = Some(BoundaryExpression::Value(
        PublicValue::admit(Value::Concrete(ConcreteValue::Bool(true))).unwrap(),
    ));
    assert!(!left.same_content(&right));
    right = left.clone();
    right.name = "other".into();
    assert!(!left.same_content(&right));
    right = left.clone();
    right.static_type = Some(TypeExpr::String);
    assert!(!left.same_content(&right));
}

#[test]
fn same_content_parser_boundary_expressions_compare_values_handles_and_variants() {
    let value: BoundaryExpression =
        BoundaryExpression::Value(PublicValue::admit(loop_value()).unwrap());
    let handle: BoundaryExpression = BoundaryExpression::Handle(UnexpandedResourceHandle::new(
        "item",
        ResourceTypePath::new("mock", "Widget"),
    ));
    assert!(value.same_content(&value));
    assert!(Some(value.clone()).same_content(&Some(value.clone())));
    assert!(handle.same_content(&handle.clone()));
    assert!(!value.same_content(&BoundaryExpression::Value(
        PublicValue::admit(Value::Concrete(ConcreteValue::Bool(true))).unwrap(),
    )));
    assert!(!value.same_content(&handle));
    assert!(!handle.same_content(&value));
    assert!(!Some(value).same_content(&None));
    assert!(
        !handle.same_content(&BoundaryExpression::Handle(UnexpandedResourceHandle::new(
            "other",
            ResourceTypePath::new("mock", "Widget")
        )))
    );
}

#[test]
fn same_content_parser_integer_arithmetic_ignores_operator_span() {
    let expression = |operator_span| ValidateExpr::IntegerArithmetic {
        lhs: Box::new(bound_argument()),
        op: IntegerOp::Add,
        rhs: Box::new(ValidateExpr::Int(1)),
        operator_span,
    };
    let left = expression(IntegerOperatorSpan::synthetic());
    let right = expression(IntegerOperatorSpan::authored(
        ModuleCallId::test_dummy_in("test.crn")
            .declaration_location()
            .clone(),
    ));

    assert!(left.same_content(&left));
    assert!(left.same_content(&left.clone()));
    // Location metadata is ignored, matching the removed derived PartialEq.
    assert!(left.same_content(&right));
}

#[test]
fn same_content_parser_validate_expressions_recurse_and_distinguish_every_variant() {
    let expressions: Vec<ParserValidateExpr> = vec![
        ValidateExpr::Bool(true),
        ValidateExpr::Int(1),
        ValidateExpr::Float(carina_provider_protocol::FiniteF64::new(1.5).unwrap()),
        ValidateExpr::Duration(std::time::Duration::from_secs(1)),
        ValidateExpr::String(literal()),
        ValidateExpr::Var("item".into()),
        ValidateExpr::Access {
            argument: "item".into(),
            path: vec![],
        },
        bound_argument(),
        ValidateExpr::IntegerArithmetic {
            lhs: Box::new(bound_argument()),
            op: IntegerOp::Add,
            rhs: Box::new(ValidateExpr::Int(1)),
            operator_span: IntegerOperatorSpan::synthetic(),
        },
        ValidateExpr::Compare {
            lhs: Box::new(bound_argument()),
            op: CompareOp::Eq,
            rhs: Box::new(ValidateExpr::Int(1)),
        },
        ValidateExpr::And(
            Box::new(bound_argument()),
            Box::new(ValidateExpr::Bool(true)),
        ),
        ValidateExpr::Or(
            Box::new(bound_argument()),
            Box::new(ValidateExpr::Bool(false)),
        ),
        ValidateExpr::Not(Box::new(bound_argument())),
        ValidateExpr::FunctionCall {
            name: "len".into(),
            args: vec![bound_argument()],
        },
        ValidateExpr::Null,
    ];
    for (i, left) in expressions.iter().enumerate() {
        assert!(left.same_content(&left.clone()));
        for (j, right) in expressions.iter().enumerate() {
            assert_eq!(left.same_content(right), i == j, "{left:?} vs {right:?}");
        }
    }
    assert!(
        !bound_argument().same_content(&ValidateExpr::BoundArgument {
            argument: "item".into(),
            operand: "item".into(),
            value: Value::Concrete(ConcreteValue::Int(1)),
        })
    );
    assert!(
        !bound_argument().same_content(&ValidateExpr::BoundArgument {
            argument: "item".into(),
            operand: "item.attr".into(),
            value: loop_value(),
        })
    );
}
