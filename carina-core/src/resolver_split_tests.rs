//! Tests for #3175: typed resolver entry points.
//!
//! - `crate::validation::deferred_types::with_session_for_test(&crate::parser::LoadedProviderContext::empty_for_test(), |session| resolve_managed_refs_with_state_and_remote(&mut [Resource], ..., session))`
//!   — pre-apply path, accepts only `Resource` slices.
//! - `crate::validation::deferred_types::with_session_for_test(&crate::parser::LoadedProviderContext::empty_for_test(), |session| resolve_live_composition_refs_post_apply(&mut [LiveComposition], &ResolvedBindings, session))`
//!   — post-apply path, takes a pre-built bindings view.
//!
//! Both are new entry points layered over the existing
//! `resolve_refs_with_state_and_remote` logic; the legacy
//! `crate::validation::deferred_types::with_session_for_test(&crate::parser::LoadedProviderContext::empty_for_test(), |session| resolve_refs_with_state_and_remote(&mut [Resource], …, session))` shim is
//! unchanged.

use std::collections::BTreeSet;
use std::collections::HashMap;

use indexmap::IndexMap;

use crate::binding_index::ResolvedBindings;
use crate::resolver::{
    resolve_live_composition_refs_post_apply, resolve_managed_refs_with_state_and_remote,
};
use crate::resource::{
    ConcreteValue, LiveComposition, LiveCompositionSignature, RelativeBindingName, Resource,
    ResourceId, RootScope, State, Value,
};

fn absolute_binding(binding: &str) -> crate::resource::AbsoluteBindingAddress {
    RootScope::new().resolve(RelativeBindingName::new(binding))
}

fn s(s: &str) -> Value {
    Value::Concrete(ConcreteValue::String(s.into()))
}

fn ref_to(binding: &str, attr: &str) -> Value {
    crate::resource::AuthoredValue::resource_ref(binding, attr, Vec::new())
        .resolve_root(&RootScope::new())
        .into_expanded()
        .expect("resolver fixture contains no parser placeholder")
}

fn make_managed(binding: &'static str, attrs: &[(&str, Value)]) -> Resource {
    let mut attributes = IndexMap::new();
    for (k, v) in attrs {
        attributes.insert((*k).into(), v.clone());
    }
    Resource {
        id: ResourceId::with_identity("aws.s3.Bucket", binding),
        attributes,
        directives: Default::default(),
        resolved_ignore_changes: Default::default(),
        prefixes: Default::default(),
        binding: Some(absolute_binding(binding)),
        dependencies: Default::default(),
        module_source: None,
        default_tag_keys: Default::default(),
        loop_provenance: Default::default(),
        quoted_string_attrs: Default::default(),
        authored_slots: Default::default(),
        declaration: Default::default(),
    }
}

fn make_virtual(binding: &'static str, attrs: &[(&str, Value)]) -> LiveComposition {
    let mut attributes: IndexMap<String, crate::resource::LiveCompositionAttribute> =
        IndexMap::new();
    for (k, v) in attrs {
        attributes.insert(
            (*k).into(),
            crate::resource::LiveCompositionAttribute::from_value(
                crate::resource::PublicValue::admit(v.clone()).unwrap(),
                None,
            ),
        );
    }
    LiveComposition {
        id: crate::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "_virtual.module",
            binding,
        )),
        signature: LiveCompositionSignature {
            arguments: IndexMap::new(),
            attributes,
            pending_constraints: Vec::new(),
        },
        binding: Some(absolute_binding(binding)),
        dependency_bindings: BTreeSet::new(),
        module_name: "m".into(),
        instance: binding.into(),
        call_path: Default::default(),
        quoted_string_attrs: Default::default(),
        declaration: Default::default(),
    }
}

#[test]
fn resolve_managed_refs_resolves_resource_ref_against_managed_sibling() {
    // Two managed resources, `b` references `a.value`.
    let a = make_managed("a", &[("value", s("hello"))]);
    let b = make_managed("b", &[("dep", ref_to("a", "value"))]);
    let mut managed = vec![a, b];

    {
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &managed,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_managed_refs_with_state_and_remote(&mut managed, &bindings, session),
        )
    }
    .expect("resolve managed");

    // After resolution `b.dep` should be the literal string from `a`.
    let dep = managed[1].attributes.get("dep").expect("dep present");
    assert_eq!(*dep, s("hello"), "expected resolved string, got {dep:?}");
}

#[test]
fn resolve_managed_refs_records_dependency_bindings() {
    let a = make_managed("a", &[("value", s("hello"))]);
    let b = make_managed("b", &[("dep", ref_to("a", "value"))]);
    let mut managed = vec![a, b];

    {
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &managed,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_managed_refs_with_state_and_remote(&mut managed, &bindings, session),
        )
    }
    .expect("resolve managed");

    assert!(
        managed[1]
            .dependencies
            .value_bindings
            .contains(&absolute_binding("a")),
        "expected dependency on `a`, got {:?}",
        managed[1].dependencies.value_bindings,
    );
}

#[test]
fn resolve_managed_refs_falls_through_state_attributes() {
    // `b` references `a.value`, but `a` has no `value` attribute in
    // its DSL — the resolved binding must come from managed current state.
    let a = make_managed("a", &[]);
    let b = make_managed("b", &[("dep", ref_to("a", "value"))]);
    let mut managed = vec![a, b];

    let mut state_attrs: HashMap<String, Value> = HashMap::new();
    state_attrs.insert("value".into(), s("from_state"));
    let mut current_states = HashMap::new();
    current_states.insert(
        managed[0].id.clone(),
        State::existing(managed[0].id.clone(), state_attrs),
    );

    {
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &managed,
            compositions: &[],
            managed_current: &crate::resource::into_plan_input_current_map_from_states(
                current_states.clone(),
                &crate::schema::SchemaRegistry::new(),
                &[],
            ),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_managed_refs_with_state_and_remote(&mut managed, &bindings, session),
        )
    }
    .expect("resolve managed");

    let dep = managed[1].attributes.get("dep").expect("dep present");
    assert_eq!(*dep, s("from_state"), "expected state value, got {dep:?}");
}

#[test]
fn resolve_data_source_refs_plan_folds_module_inputs_without_old_replacement_identifiers() {
    use crate::binding_index::{LivePreApplyInputs, ManagedBindingStability};
    use crate::data_source_value::DataSourceValues;
    use crate::resolver::{DataSourceRefResolution, resolve_data_source_refs};
    use crate::resource::DataSource;

    let managed = [make_managed("m.r", &[("replacement_key", s("k2"))])];
    let compositions = [make_virtual(
        "m",
        &[
            ("rk", ref_to("m.r", "replacement_key")),
            ("rid", ref_to("m.r", "identifier")),
        ],
    )];
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(
            managed[0].id.clone(),
            State::existing(
                managed[0].id.clone(),
                HashMap::from([
                    ("replacement_key".into(), s("k1")),
                    ("identifier".into(), s("old-id")),
                ]),
            )
            .with_identifier("old-id"),
        )]),
        &crate::schema::SchemaRegistry::new(),
        &managed,
    );
    let bindings = ResolvedBindings::pre_apply_live_with_stability(
        LivePreApplyInputs {
            managed: &managed,
            compositions: &compositions,
            managed_current: &current,
            data_source_values: &DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
        &HashMap::from([(managed[0].id.clone(), ManagedBindingStability::Unavailable)]),
    );
    for (binding, known, pending) in [("m", "rk", "rid"), ("m.r", "replacement_key", "identifier")]
    {
        let source = DataSource::with_provider("mock", "iam.Roles", "q", None)
            .with_attribute("name_regex", ref_to(binding, known))
            .with_attribute("pending", ref_to(binding, pending));
        for mode in [
            DataSourceRefResolution::Current,
            DataSourceRefResolution::Plan,
        ] {
            let mut resolved = source.clone();
            crate::validation::deferred_types::with_session_for_test(
                &crate::parser::LoadedProviderContext::empty_for_test(),
                |session| {
                    resolve_data_source_refs(
                        std::slice::from_mut(&mut resolved),
                        &bindings,
                        mode,
                        session,
                    )
                },
            )
            .unwrap();
            assert_eq!(resolved.attributes["name_regex"], s("k2"));
            assert_eq!(
                resolved.attributes["pending"],
                match mode {
                    DataSourceRefResolution::Current => s("old-id"),
                    DataSourceRefResolution::Plan => source.attributes["pending"].clone(),
                }
            );
        }
    }
}

#[test]
fn resolve_live_composition_refs_post_apply_uses_provided_bindings() {
    // Bindings built externally (#3177's job at apply time). Verify
    // that the post-apply entry resolves `LiveComposition` refs
    // against the supplied view.
    let referenced = make_managed("a", &[("value", s("post_apply_value"))]);
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs::<
        crate::resource::UnexpandedDependencyFields,
    > {
        managed: std::slice::from_ref(&referenced),
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });

    let mut compositions = vec![make_virtual("v", &[("forwarded", ref_to("a", "value"))])];
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| resolve_live_composition_refs_post_apply(&mut compositions, &bindings, session),
    )
    .expect("resolve compositions");

    let forwarded = compositions[0]
        .signature
        .attributes
        .get("forwarded")
        .expect("forwarded present");
    assert_eq!(
        forwarded.value().expect("value composition attribute"),
        s("post_apply_value")
    );
}

#[test]
fn resolve_live_composition_refs_post_apply_picks_post_apply_value_not_pre_apply() {
    // #3169 root cause: a composition that references a managed Role
    // gets the *pre-apply* ARN if resolution runs against the
    // pre-apply state, and the *post-apply* ARN if it runs against
    // the post-apply state. Verify the post-apply entry selects the
    // post-apply value when handed the post-apply bindings view.
    let role = make_managed("role", &[("arn", s("post_apply_arn"))]);
    let post_apply_bindings =
        ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: std::slice::from_ref(&role),
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });

    let mut compositions = vec![make_virtual("rd", &[("role_arn", ref_to("role", "arn"))])];
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            resolve_live_composition_refs_post_apply(
                &mut compositions,
                &post_apply_bindings,
                session,
            )
        },
    )
    .expect("resolve compositions");

    let role_arn = compositions[0]
        .signature
        .attributes
        .get("role_arn")
        .expect("role_arn present");
    assert_eq!(
        role_arn.value().expect("value composition attribute"),
        s("post_apply_arn"),
        "expected post-apply ARN, got {role_arn:?}",
    );
}

#[test]
fn resolve_live_composition_refs_post_apply_leaves_non_ref_values_intact() {
    // A literal attribute on a `LiveComposition` should be preserved
    // verbatim by the post-apply pass.
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs::<
        crate::resource::UnexpandedDependencyFields,
    > {
        managed: &[],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let mut compositions = vec![make_virtual("v", &[("literal", s("kept"))])];

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| resolve_live_composition_refs_post_apply(&mut compositions, &bindings, session),
    )
    .expect("resolve compositions");

    let literal = compositions[0]
        .signature
        .attributes
        .get("literal")
        .expect("literal present");
    assert_eq!(
        literal.value().expect("value composition attribute"),
        s("kept")
    );
}

#[test]
fn resolve_managed_refs_with_empty_slice_is_ok() {
    let mut managed: Vec<Resource> = Vec::new();
    {
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &managed,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_managed_refs_with_state_and_remote(&mut managed, &bindings, session),
        )
    }
    .expect("empty managed slice resolves cleanly");
    assert!(managed.is_empty());
}

#[test]
fn resolve_live_composition_refs_post_apply_with_empty_slice_is_ok() {
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &[] as &[Resource],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let mut compositions: Vec<LiveComposition> = Vec::new();
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| resolve_live_composition_refs_post_apply(&mut compositions, &bindings, session),
    )
    .expect("empty composition slice resolves cleanly");
    assert!(compositions.is_empty());
}

#[test]
fn resolve_managed_refs_legacy_shim_produces_identical_result() {
    // Equivalence guard: feeding the same managed-only inputs through
    // the new typed entry and the legacy `&mut [Resource]` shim must
    // produce identical attributes.
    let a_new = make_managed("a", &[("value", s("hi"))]);
    let b_new = make_managed("b", &[("dep", ref_to("a", "value"))]);
    let mut managed = vec![a_new.clone(), b_new.clone()];

    {
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &managed,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_managed_refs_with_state_and_remote(&mut managed, &bindings, session),
        )
    }
    .expect("resolve managed");

    let mut legacy: Vec<Resource> = vec![a_new.clone(), b_new.clone()];
    {
        let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
            managed: &legacy,
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                crate::resolver::resolve_refs_with_state_and_remote(&mut legacy, &bindings, session)
            },
        )
        .expect("resolve legacy");
    }

    for (m, l) in managed.iter().zip(legacy.iter()) {
        assert_eq!(
            m.attributes,
            l.attributes,
            "managed/legacy attribute divergence for {}",
            m.id.identity_str().expect("resolved identity"),
        );
        // `dependency_bindings` is the second mutation the legacy
        // pipeline performs; the bridge's writeback contract names
        // both fields, so the equivalence guard does too.
        assert_eq!(
            m.dependencies.value_bindings,
            l.dependencies.value_bindings,
            "managed/legacy dependency_bindings divergence for {}",
            m.id.identity_str().expect("resolved identity"),
        );
    }
}
