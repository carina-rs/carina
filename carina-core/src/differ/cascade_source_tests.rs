use super::*;
use crate::parser::{UnexpandedDependencies, UnexpandedDependencyOperand};

fn resource(identity: &'static str) -> Resource {
    Resource::with_provider("mock", "test.Resource", identity, Some("west".into()))
        .with_root_binding("consumer")
}

fn string(value: &str) -> Value {
    Value::Concrete(ConcreteValue::String(value.into()))
}

#[test]
fn cascade_source_carries_prefix_values_and_uncarried_dependency_provenance() {
    let prefix_source = resource("prefix-source").with_root_binding("src");
    let other_source = resource("other-source").with_root_binding("other");
    let explicit_source = resource("explicit-source").with_root_binding("explicit");
    let prefix_id = ResolvedResourceId::new(prefix_source.id.clone());
    let other_id = ResolvedResourceId::new(other_source.id.clone());
    let explicit_id = ResolvedResourceId::new(explicit_source.id.clone());
    let expression = Value::root_resource_ref("other", "identifier", vec![]);
    let mut authored = resource("authored")
        .with_attribute(
            "name_prefix",
            Value::root_resource_ref("src", "comment", vec![]),
        )
        .with_attribute("comment", expression.clone());
    authored.dependencies.depends_on =
        UnexpandedDependencies::new_for_test(vec![UnexpandedDependencyOperand::BareBinding(
            crate::resource::absolute_binding_address_for_test("explicit"),
        )]);
    let mut canonical = resource("canonical")
        .with_attribute("name", string("p1-reconciled"))
        .with_attribute("comment", string("resolved-identifier"));
    canonical.prefixes.insert("name".into(), "p1-".into());
    let graph = ExpandedBindingIndex::for_test_resources(&[
        prefix_source,
        other_source,
        explicit_source,
        canonical.clone(),
    ])
    .unwrap();

    let CascadeSource(source) = CascadeSource::new(
        CanonicalAuthoredPair::for_test(&canonical, authored),
        &graph,
        &SchemaRegistry::new(),
    )
    .unwrap();

    assert_eq!(source.id, canonical.id);
    assert_eq!(source.prefixes, canonical.prefixes);
    assert_eq!(source.attributes["name"], canonical.attributes["name"]);
    assert!(!source.attributes.contains_key("name_prefix"));
    assert_eq!(source.attributes["comment"], expression);
    assert_eq!(
        source.value_dependencies(),
        &[prefix_id.clone(), other_id.clone()].into_iter().collect()
    );
    assert_eq!(
        source
            .referencing_attributes(&prefix_id)
            .collect::<Vec<_>>(),
        [("name_prefix", "src.comment")]
    );
    assert_eq!(
        source.referencing_attributes(&other_id).collect::<Vec<_>>(),
        [("comment", "other.identifier")]
    );
    assert_eq!(
        source.known_dependency_reads(&prefix_id),
        Some(&BTreeSet::from(["comment".into()]))
    );
    assert_eq!(
        source.known_dependency_reads(&other_id),
        Some(&BTreeSet::from(["identifier".into()]))
    );
    assert_eq!(
        source.explicit_dependencies(),
        &[explicit_id.clone()].into_iter().collect()
    );
    assert_eq!(
        source.persisted_value_destroy_dependencies(),
        &crate::resource::PersistedDestroyDependencies::from_graph_projection([
            prefix_id, other_id
        ])
    );
    assert_eq!(
        source.persisted_explicit_destroy_dependencies(),
        &crate::resource::PersistedDestroyDependencies::from_graph_projection([explicit_id])
    );
}

#[test]
fn cascade_source_rejects_missing_authored_prefix_dependency() {
    let mut canonical = resource("canonical").with_attribute("name", string("p1-reconciled"));
    canonical.prefixes.insert("name".into(), "p1-".into());
    let authored = resource("authored").with_attribute(
        "name_prefix",
        Value::root_resource_ref("missing", "comment", vec![]),
    );
    let graph = ExpandedBindingIndex::for_test_resources(std::slice::from_ref(&canonical)).unwrap();

    let error = CascadeSource::new(
        CanonicalAuthoredPair::for_test(&canonical, authored),
        &graph,
        &SchemaRegistry::new(),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ExpandedGraphResolutionError::MissingDependency { reference, .. } if reference == "missing"
    ));
}

#[test]
#[should_panic(expected = "paired resolved resource resources must keep provider order stable")]
fn cascade_source_rejects_mismatched_provider() {
    let canonical = resource("canonical");
    let mut authored = resource("authored");
    authored.id.provider = "other".into();
    let graph = ExpandedBindingIndex::for_test_resources(std::slice::from_ref(&canonical)).unwrap();
    let _ = CascadeSource::new(
        CanonicalAuthoredPair::for_test(&canonical, authored),
        &graph,
        &SchemaRegistry::new(),
    );
}

#[test]
#[should_panic(expected = "paired resolved resource resources must keep type order stable")]
fn cascade_source_rejects_mismatched_resource_type() {
    let canonical = resource("canonical");
    let mut authored = resource("authored");
    authored.id.resource_type = "test.Other".into();
    let graph = ExpandedBindingIndex::for_test_resources(std::slice::from_ref(&canonical)).unwrap();
    let _ = CascadeSource::new(
        CanonicalAuthoredPair::for_test(&canonical, authored),
        &graph,
        &SchemaRegistry::new(),
    );
}

#[test]
#[should_panic(
    expected = "paired resolved resource resources must keep provider instance order stable"
)]
fn cascade_source_rejects_mismatched_provider_instance() {
    let canonical = resource("canonical");
    let mut authored = resource("authored");
    authored.id.provider_instance = Some("east".into());
    let graph = ExpandedBindingIndex::for_test_resources(std::slice::from_ref(&canonical)).unwrap();
    let _ = CascadeSource::new(
        CanonicalAuthoredPair::for_test(&canonical, authored),
        &graph,
        &SchemaRegistry::new(),
    );
}
