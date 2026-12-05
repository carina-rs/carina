use super::*;
use crate::schema::{
    AttributeSchema, AttributeType as DraftType, IntIdentityLayer, IntMemberConstraints,
    ListElements, ResourceSchema, StringIdentityLayer, StringMemberConstraints, StructField,
    TypeIdentity,
};

fn project(attr: DraftType) -> SchemaTypeProjection {
    let schema = ResourceSchema::new("ProjectionProbe")
        .attribute(AttributeSchema::provider_populated("value", attr).build())
        .with_def("Nested", DraftType::string())
        .validate()
        .unwrap();
    attribute_type_to_type_expr(&schema.as_schema().attributes["value"].attr_type, "mock")
}

fn assert_lossy(attr: DraftType, expected: TypeExpr) {
    assert_eq!(project(attr), SchemaTypeProjection::lossy(expected));
}

#[test]
fn closed_and_metadata_only_enums_drop_identity_and_values() {
    for values in [Some(vec!["a".into(), "b".into()]), None] {
        assert_lossy(
            DraftType::enum_(
                TypeIdentity::new(Some("mock"), ["ProjectionProbe"], "Choice"),
                values,
                vec![],
                None,
                None,
            ),
            TypeExpr::String,
        );
    }
}

#[test]
fn anonymous_string_identity_and_member_constraints_are_lossy() {
    for attr in [
        DraftType::refined_string(None, None, Some((Some(1), Some(8))), None),
        DraftType::string_member(
            StringIdentityLayer::new(None, None, None, None),
            StringMemberConstraints::new(None, Some((Some(1), Some(8)))),
        ),
    ] {
        assert_lossy(attr, TypeExpr::String);
    }
}

#[test]
fn anonymous_int_identity_and_member_bounds_are_lossy() {
    for attr in [
        DraftType::refined_int(None, Some((Some(1), Some(8)))),
        DraftType::int_member(
            IntIdentityLayer::new(None, None),
            IntMemberConstraints::new(Some((Some(1), Some(8)))),
        ),
    ] {
        assert_lossy(attr, TypeExpr::Int);
    }
}

#[test]
fn anonymous_float_bounds_are_lossy() {
    assert_lossy(
        DraftType::refined_float(
            None,
            Some((Some(crate::FiniteF64::new(1.0).unwrap()), None)),
        ),
        TypeExpr::Float,
    );
}

#[test]
fn list_policies_are_lossy() {
    for attr in [
        DraftType::refined_list(
            DraftType::string(),
            true,
            Some((Some(1), None)),
            ListElements::AllowDuplicates,
        ),
        DraftType::refined_list(DraftType::string(), true, None, ListElements::Unique),
        DraftType::unordered_list(DraftType::string()),
    ] {
        assert_lossy(attr, TypeExpr::List(Box::new(TypeExpr::String)));
    }
}

#[test]
fn map_keys_and_entry_bounds_are_lossy() {
    for attr in [
        DraftType::map_with_key(
            DraftType::enum_(
                TypeIdentity::bare("Keys"),
                Some(vec!["a".into()]),
                vec![],
                None,
                None,
            ),
            DraftType::string(),
        ),
        DraftType::refined_map(
            DraftType::string(),
            DraftType::string(),
            Some((Some(1), None)),
        ),
    ] {
        assert_lossy(attr, TypeExpr::Map(Box::new(TypeExpr::String)));
    }
}

#[test]
fn optional_struct_fields_are_lossy() {
    assert_lossy(
        DraftType::struct_(
            "Optional",
            vec![StructField::optional("field", DraftType::string()).build()],
        ),
        TypeExpr::Struct {
            fields: vec![("field".into(), TypeExpr::String)],
        },
    );
}

#[test]
fn union_and_schema_ref_placeholders_are_lossy() {
    for attr in [
        DraftType::union(vec![DraftType::int(), DraftType::string()]),
        DraftType::ref_("Nested"),
    ] {
        assert_lossy(attr, TypeExpr::String);
    }
}

#[test]
fn identified_scalar_member_restrictions_are_lossy() {
    for attr in [
        DraftType::string_member(
            StringIdentityLayer::new(Some(TypeIdentity::bare("MemberString")), None, None, None),
            StringMemberConstraints::new(None, Some((Some(1), Some(8)))),
        ),
        DraftType::int_member(
            IntIdentityLayer::new(Some(TypeIdentity::bare("MemberInt")), None),
            IntMemberConstraints::new(Some((Some(1), Some(8)))),
        ),
    ] {
        let projected = project(attr);
        assert!(!projected.is_exact_scalar());
        assert!(matches!(
            projected.legacy_type(),
            TypeExpr::SchemaType { .. }
        ));
    }
}

#[test]
fn complete_single_scalar_projections_remain_exact() {
    for (attr, expected) in [
        (DraftType::string(), TypeExpr::String),
        (DraftType::int(), TypeExpr::Int),
        (DraftType::float(), TypeExpr::Float),
        (DraftType::bool(), TypeExpr::Bool),
    ] {
        let projected = project(attr);
        assert!(projected.is_exact_scalar(), "{projected:?}");
        assert_eq!(projected.legacy_type(), &expected);
    }
    for attr in [
        DraftType::refined_string(
            Some(TypeIdentity::bare("BoundedString")),
            None,
            Some((Some(1), Some(8))),
            None,
        ),
        DraftType::refined_int(
            Some(TypeIdentity::bare("BoundedInt")),
            Some((Some(1), Some(8))),
        ),
        DraftType::reference(
            TypeIdentity::bare("Reference"),
            None,
            Some((Some(1), Some(8))),
        ),
    ] {
        let projected = project(attr);
        assert!(projected.is_exact_scalar(), "{projected:?}");
        assert!(matches!(
            projected.legacy_type(),
            TypeExpr::SchemaType { .. }
        ));
    }
}

#[test]
fn containers_and_other_non_scalar_projections_are_never_exact() {
    for (attr, expected) in [
        (DraftType::duration(), TypeExpr::Duration),
        (
            DraftType::list(DraftType::string()),
            TypeExpr::List(Box::new(TypeExpr::String)),
        ),
        (
            DraftType::map(DraftType::string()),
            TypeExpr::Map(Box::new(TypeExpr::String)),
        ),
        (
            DraftType::struct_(
                "Required",
                vec![StructField::required("field", DraftType::int()).build()],
            ),
            TypeExpr::Struct {
                fields: vec![("field".into(), TypeExpr::Int)],
            },
        ),
    ] {
        assert_lossy(attr, expected);
    }
}
