use super::*;
use crate::schema::{AttributeSchema, AttributeType, ResourceSchema, SchemaRegistry, StructField};

#[test]
fn element_judgement_retains_lossy_iterable_projection() {
    let wrapper = AttributeType::struct_(
        "Wrapper",
        vec![
            StructField::required(
                "choice",
                AttributeType::union(vec![AttributeType::int(), AttributeType::string()]),
            )
            .build(),
        ],
    );
    let schema = ResourceSchema::new("Source")
        .attribute(
            AttributeSchema::provider_populated("wrappers", AttributeType::list(wrapper.clone()))
                .build(),
        )
        .attribute(AttributeSchema::optional("copy", wrapper).build())
        .validate()
        .unwrap();
    let mut schemas = SchemaRegistry::new();
    schemas.insert("mock", schema);
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let parsed = crate::parser::parse_file(
        "let r = mock.Source {}\nlet copies = for item in r.wrappers { mock.Source { copy = item } }\n",
        std::path::Path::new("projection.crn"),
        &context,
    )
    .unwrap();
    let report = judge_expressions(&parsed, &schemas, &context);
    let mut checked = 0;
    for (key, syntax) in report.syntax_nodes.iter() {
        if matches!(syntax.kind, ExprKind::Element) {
            let element = report.nodes.get(key).expect("judged loop element");
            let projected = element.schema_type_projection().unwrap();
            assert!(!projected.is_exact_scalar(), "{element:?}");
            assert!(matches!(projected.legacy_type(), TypeExpr::Struct { .. }));
            checked += 1;
        }
    }
    assert!(checked > 0, "fixture must exercise an Element node");
}
