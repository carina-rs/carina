//! Tests for #3176: typed `ResolvedBindings` constructors.
//!
//! - `ResolvedBindings::pre_apply_live(LivePreApplyInputs)` is the unified pre-apply constructor;
//!   pre-apply bindings from a managed slice plus current state.
//! - `ResolvedBindings::layer_live_compositions_post_apply(&mut self, &[LiveComposition])` —
//!   layer composition bindings on top, called only after managed bindings exist.
//!
//! the legacy `from_*_with_state` entries have been removed (carina#3248).
//! a thin shim over the two new entry points.

use std::collections::BTreeSet;
use std::collections::HashMap;

use indexmap::IndexMap;

use crate::binding_index::{LivePostObservationInputs, ObservedManagedBindings, ResolvedBindings};
use crate::resolver::{
    ValueResolution, resolve_required_ref_value_status as resolve_ref_value_status,
};
use crate::resource::{
    AbsoluteBindingAddress, ExpandedConcreteValue as ConcreteValue,
    ExpandedDeferredValue as DeferredValue, ExpandedLiveComposition as LiveComposition,
    ExpandedLiveCompositionSignature as LiveCompositionSignature, ExpandedResource as Resource,
    ExpandedValue as Value, RelativeBindingName, ResourceId, RootScope, State,
};

fn absolute_binding(binding: &str) -> AbsoluteBindingAddress {
    RootScope::new().resolve(RelativeBindingName::new(binding))
}

fn s(s: &str) -> Value {
    Value::Concrete(ConcreteValue::String(s.into()))
}

#[test]
fn managed_views_split_required_absence_from_fallback_absence() {
    use crate::binding_index::{
        BindingCompleteness, LivePreApplyInputs, LivePreDataSourceReadInputs, SavedPreApplyInputs,
        WaitAliasSpec,
    };
    use crate::data_source_value::DataSourceValues;

    let managed = [make_managed("a", &[])];
    let observed_current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(
            managed[0].id.clone(),
            State::existing(
                managed[0].id.clone(),
                HashMap::from([("observed".into(), s("value"))]),
            )
            .with_identifier("source-id"),
        )]),
        &crate::schema::SchemaRegistry::new(),
        &[],
    );
    let data = DataSourceValues::<crate::resource::ModuleSource>::empty();
    let remote = Default::default();
    let aliases = [WaitAliasSpec {
        binding: absolute_binding("ready"),
        target: absolute_binding("a"),
    }];
    let saved = [crate::resource::SavedResource::from(
        managed[0].clone().with_dependency_phase(()),
    )];
    let empty = HashMap::new();
    for (present, current) in [(true, &observed_current), (false, &empty)] {
        let inputs = || LivePreApplyInputs {
            managed: &managed,
            compositions: &[],
            managed_current: current,
            data_source_values: &data,
            remote_bindings: &remote,
            wait_aliases: &aliases,
        };
        let views = [
            (false, ResolvedBindings::pre_apply_live(inputs())),
            (
                true,
                ResolvedBindings::post_observation_live(LivePostObservationInputs {
                    managed: ObservedManagedBindings::from_current(
                        [(&managed[0].id, managed[0].binding.as_ref().unwrap())],
                        current,
                        &crate::provider::RawSavedAttrs::default()
                            .lift(&crate::schema::SchemaRegistry::new()),
                    ),
                    compositions: &[],
                    data_source_values: &data,
                    remote_bindings: &remote,
                    wait_aliases: &aliases,
                }),
            ),
            (
                false,
                ResolvedBindings::pre_data_source_read_live(LivePreDataSourceReadInputs {
                    managed: &managed,
                    compositions: &[],
                    data_sources: &[],
                    managed_current: current,
                    remote_bindings: &remote,
                    wait_aliases: &aliases,
                }),
            ),
            (
                false,
                ResolvedBindings::pre_apply_from_managed(
                    managed.iter(),
                    &[],
                    current,
                    &data,
                    &remote,
                    &aliases,
                ),
            ),
            (
                false,
                ResolvedBindings::pre_data_source_read_from_managed(
                    managed.iter(),
                    &[],
                    &[],
                    current,
                    &remote,
                    &aliases,
                ),
            ),
            (
                false,
                ResolvedBindings::pre_apply_saved(SavedPreApplyInputs {
                    managed: &saved,
                    compositions: &[],
                    managed_current: current,
                    data_source_values: &DataSourceValues::empty(),
                    remote_bindings: &remote,
                    wait_aliases: &aliases,
                }),
            ),
        ];
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| {
                for (observed, bindings) in views {
                    let expected = if observed && !present {
                        None
                    } else if !present {
                        Some(BindingCompleteness::Incomplete)
                    } else if observed {
                        Some(BindingCompleteness::Complete)
                    } else {
                        Some(BindingCompleteness::Unplanned)
                    };
                    for name in ["a", "ready"] {
                        assert_eq!(bindings.completeness(name), expected.as_ref());
                        assert_eq!(
                            bindings.attribute_absence_is_definitive(name, "comment"),
                            observed && present
                        );
                        let missing = Value::root_resource_ref(name, "comment", vec![]);
                        let fallback = Value::Deferred(DeferredValue::Coalesce {
                            value: Box::new(missing.clone()),
                            default: Box::new(s("fallback")),
                        });
                        if observed && present {
                            assert!(matches!(
                                resolve_ref_value_status(&missing, &bindings, session),
                                Err(crate::resolver::ResolutionError::MissingManagedAttribute {
                                    reason: crate::binding_index::ManagedAttributeAbsenceReason::NotReturned,
                                    ..
                                })
                            ));
                        } else {
                            assert!(matches!(
                                resolve_ref_value_status(&missing, &bindings, session),
                                Ok(ValueResolution::Unknown(_))
                            ));
                        }
                        if present {
                            crate::assert_differ_eq!(
                                crate::resolver::resolve_deferred_value_for_plan(
                                    &fallback, &bindings, session
                                ),
                                Ok(s("fallback")),
                            );
                        } else {
                            assert!(matches!(
                                resolve_ref_value_status(&fallback, &bindings, session),
                                Ok(ValueResolution::Unknown(_))
                            ));
                        }
                        assert_eq!(
                            bindings.attribute_value_is_definitive(name, "observed"),
                            present
                        );
                        let value = Value::root_resource_ref(name, "observed", vec![]);
                        if present {
                            crate::assert_differ_eq!(
                                crate::resolver::resolve_deferred_value_for_plan(
                                    &value, &bindings, session
                                ),
                                Ok(s("value")),
                            );
                        } else {
                            assert!(matches!(
                                resolve_ref_value_status(&value, &bindings, session),
                                Ok(ValueResolution::Unknown(_))
                            ));
                        }
                    }
                }
            },
        );
    }
}

#[test]
fn managed_absence_remains_typed_until_the_authored_consumer_requires_it() {
    use crate::binding_index::{BindingCompleteness, BindingValueSource};
    use crate::resolver::{ResolvedExpression, resolve_required_ref_value};

    let child = Value::root_resource_ref("child", "comment", vec![]);
    let mut bindings = ResolvedBindings::default();
    bindings.set_with_completeness(
        "child",
        HashMap::new(),
        BindingValueSource::Managed,
        BindingCompleteness::Complete,
    );
    let mut compositions = [make_virtual("inst", &[("out", child.clone())])];
    bindings
        .layer_live_compositions_post_apply(&compositions)
        .unwrap();
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            let read = crate::resolver::resolve_ref_value(&child, &bindings, session).unwrap();
            let ResolvedExpression::ManagedAbsence { pending, absence } = read else {
                panic!("an observed managed miss must retain its typed outcome");
            };
            crate::assert_differ_eq!(pending, child.clone());
            assert!(matches!(
                absence.into_error(),
                crate::resolver::ResolutionError::MissingManagedAttribute { .. }
            ));
            assert!(matches!(
                resolve_required_ref_value(&child, &bindings, session),
                Err(crate::resolver::ResolutionError::MissingManagedAttribute { .. })
            ));
            assert!(matches!(
                crate::resolver::resolve_ref_value_status(&child, &bindings, session),
                Ok(ResolvedExpression::ManagedAbsence {
                    pending: ValueResolution::Absent(_),
                    ..
                })
            ));
            let forwarded = Value::root_resource_ref("inst", "out", vec![]);
            crate::assert_differ_eq!(
                resolve_required_ref_value(&forwarded, &bindings, session),
                Ok(child.clone()),
            );
            crate::resolver::resolve_live_composition_refs_post_apply(
                &mut compositions,
                &bindings,
                session,
            )
            .unwrap();
            crate::assert_differ_eq!(
                compositions[0].signature.attributes["out"].value(),
                Some(child.clone())
            );
        },
    );
}

#[test]
fn known_plan_stability_refines_prior_and_new_resource_absence() {
    use crate::binding_index::{LivePreApplyInputs, ManagedBindingStability};
    let managed = [make_managed("a", &[])];
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(
            managed[0].id.clone(),
            State::existing(
                managed[0].id.clone(),
                HashMap::from([("observed".into(), s("value"))]),
            )
            .with_identifier("source-id"),
        )]),
        &crate::schema::SchemaRegistry::new(),
        &[],
    );
    for (present, stability, missing, absent) in [
        (
            true,
            ManagedBindingStability::NoPlannedEffect,
            "comment",
            true,
        ),
        (true, ManagedBindingStability::Unavailable, "comment", false),
        (
            false,
            ManagedBindingStability::Unavailable,
            "comment",
            false,
        ),
        (
            true,
            ManagedBindingStability::Updating {
                changed_attributes: Default::default(),
                refreshable_attributes: ["output".into()].into(),
            },
            "output",
            false,
        ),
        (
            true,
            ManagedBindingStability::Updating {
                changed_attributes: Default::default(),
                refreshable_attributes: ["output".into()].into(),
            },
            "comment",
            true,
        ),
    ] {
        let empty = HashMap::new();
        let bindings = ResolvedBindings::pre_apply_live_with_stability(
            LivePreApplyInputs {
                managed: &managed,
                compositions: &[],
                managed_current: if present { &current } else { &empty },
                data_source_values: &crate::data_source_value::DataSourceValues::empty(),
                remote_bindings: &Default::default(),
                wait_aliases: &[],
            },
            &HashMap::from([(managed[0].id.clone(), stability)]),
        );
        assert_eq!(
            bindings.attribute_absence_is_definitive("a", missing),
            absent
        );
        assert_eq!(
            bindings.attribute_snapshot_absence_is_definitive("a", missing),
            absent
        );
    }
}

#[test]
fn managed_attribute_modes_follow_observations_and_wait_aliases() {
    use crate::binding_index::{
        BindingCompleteness, BindingValueSource, ManagedAttributeInputMode,
        SecretPreservingAttributes, WaitAliasSpec,
    };
    use crate::schema::{
        PatternAttributeSchema, PatternAttributeType, PatternResourceSchema, SchemaRegistry,
    };

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("Widget")
            .attribute(
                PatternAttributeSchema::optional("comment", PatternAttributeType::string()).build(),
            )
            .attribute(
                PatternAttributeSchema::provider_populated(
                    "identifier",
                    PatternAttributeType::string(),
                )
                .build(),
            )
            .validate()
            .unwrap(),
    );
    let managed = [Resource::with_provider("mock", "Widget", "src", None)
        .with_absolute_binding(absolute_binding("src"))];
    let state: State = State::existing(managed[0].id.clone(), HashMap::new()).with_identifier("id");
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(managed[0].id.clone(), state.clone())]),
        &schemas,
        &managed,
    );
    let observed = ResolvedBindings::post_observation_live(LivePostObservationInputs {
        managed: ObservedManagedBindings::from_current(
            [(&managed[0].id, managed[0].binding.as_ref().unwrap())],
            &current,
            &crate::provider::RawSavedAttrs::default().lift(&crate::schema::SchemaRegistry::new()),
        ),
        compositions: &[],
        data_source_values: &crate::data_source_value::DataSourceValues::<
            crate::resource::ModuleSource,
        >::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[WaitAliasSpec {
            binding: absolute_binding("ready"),
            target: absolute_binding("src"),
        }],
    });
    let mut applied = ResolvedBindings::default();
    let empty = HashMap::<String, Value>::new();
    let attributes = SecretPreservingAttributes::from_provider_values(&empty, &empty);
    applied.record_applied(
        Some("src"),
        &attributes,
        &state,
        BindingCompleteness::Complete,
        BindingValueSource::Managed,
        &schemas,
        crate::binding_index::AppliedOrigin::for_test(None, None),
    );
    let mut origin = crate::binding_index::AppliedOrigin::for_test(None, None);
    let (wait_attributes, wait_source) = applied
        .secret_preserving_wait_snapshot(&absolute_binding("src"), &mut origin)
        .unwrap();
    applied.record_applied(
        Some("ready"),
        &wait_attributes,
        &state,
        BindingCompleteness::Complete,
        wait_source,
        &schemas,
        origin,
    );
    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::LoadedProviderContext::empty_for_test(),
        |session| {
            for (bindings, names) in [
                (&observed, &["src", "ready"][..]),
                (&applied, &["src", "ready"][..]),
            ] {
                for name in names {
                    for (attribute, expected) in [
                        ("comment", ManagedAttributeInputMode::UserSettable),
                        ("identifier", ManagedAttributeInputMode::ProviderPopulated),
                    ] {
                        let error = crate::resolver::resolve_required_ref_value_status(
                            &Value::root_resource_ref(*name, attribute, vec![]),
                            bindings,
                            session,
                        )
                        .unwrap_err();
                        let crate::resolver::ResolutionError::MissingManagedAttribute {
                            mode,
                            producer,
                            ..
                        } = error
                        else {
                            panic!("expected the typed managed absence");
                        };
                        assert_eq!(mode, expected);
                        assert_eq!(producer, "src");
                    }
                }
            }
        },
    );
}

#[test]
fn final_plan_refines_unplanned_absence_and_keeps_new_and_replaced_values_pending() {
    use crate::binding_index::{BindingCompleteness, LivePreApplyInputs, WaitAliasSpec};
    let managed = [make_managed("a", &[])];
    for (present, create, expected) in [
        (true, false, BindingCompleteness::Complete),
        (true, true, BindingCompleteness::Replaced),
        (false, true, BindingCompleteness::Incomplete),
    ] {
        let current = crate::resource::into_plan_input_current_map_from_states(
            if present {
                HashMap::from([(
                    managed[0].id.clone(),
                    State::existing(
                        managed[0].id.clone(),
                        HashMap::from([("observed".into(), s("value"))]),
                    )
                    .with_identifier("source-id"),
                )])
            } else {
                HashMap::new()
            },
            &crate::schema::SchemaRegistry::new(),
            &[],
        );
        let mut bindings = ResolvedBindings::pre_apply_live(LivePreApplyInputs {
            managed: &managed,
            compositions: &[],
            managed_current: &current,
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[WaitAliasSpec {
                binding: absolute_binding("ready"),
                target: absolute_binding("a"),
            }],
        });
        let mut plan = crate::plan::Plan::new();
        if create {
            plan.add(crate::effect::Effect::Create(
                crate::resource::ResolvedResource::new(
                    managed[0].clone().with_dependency_phase(()),
                ),
            ));
        }
        bindings.apply_plan_stability(
            &managed,
            &current,
            &plan,
            &crate::schema::SchemaRegistry::new(),
        );
        for name in ["a", "ready"] {
            assert_eq!(bindings.completeness(name), Some(&expected));
            assert_eq!(
                bindings.attribute_snapshot_absence_is_definitive(name, "comment"),
                present && !create
            );
            assert_eq!(
                bindings.attribute_absence_is_definitive(name, "comment"),
                present && !create
            );
            assert_eq!(
                bindings.attribute_value_is_definitive(name, "observed"),
                present && !create
            );
        }
    }
}

#[test]
fn updating_changed_iterable_defers_missing_element_output() {
    use crate::binding_index::{LivePreApplyInputs, ManagedBindingStability};
    use crate::parser::{ProviderContext, parse};

    let mut parsed = parse(
        r#"
        let x = mock.test.Source {}
        let children = for (_, r) in x.rules {
            mock.test.Target { name = r.id }
        }
        "#,
        &ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("parse deferred loop")
    .into_expanded(
        &crate::schema::SchemaRegistry::new(),
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
    )
    .expect("expand parser placeholders");
    let desired_rules = Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
        ConcreteValue::Map(IndexMap::from([("name".into(), s("new-rule"))])),
    )]));
    let resource = make_managed("x", &[("rules", desired_rules)]);
    let current = crate::resource::into_plan_input_current_map_from_states(
        HashMap::from([(
            resource.id.clone(),
            State::<crate::resource::NoPlaceholder>::existing(resource.id.clone(), HashMap::new())
                .with_identifier("source-id"),
        )]),
        &crate::schema::SchemaRegistry::new(),
        &[],
    );
    let stability = HashMap::from([(
        resource.id.clone(),
        ManagedBindingStability::Updating {
            changed_attributes: ["rules".into()].into(),
            refreshable_attributes: Default::default(),
        },
    )]);
    let bindings = ResolvedBindings::pre_apply_live_with_stability(
        LivePreApplyInputs {
            managed: &[resource],
            compositions: &[],
            managed_current: &current,
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        },
        &stability,
    );

    crate::validation::deferred_types::with_session_for_test(
        &crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty()),
        |session| {
            parsed.expand_deferred_for_expressions(&bindings.project_iterable_bindings(), session)
        },
    )
    .expect("provider-filled element outputs in changed authored rules must defer");
    let name = parsed
        .resources
        .iter()
        .find(|resource| {
            resource.binding.as_ref().map(|binding| binding.as_str()) == Some("children[0]")
        })
        .and_then(|resource| resource.get_attr("name"))
        .expect("expanded child");
    assert!(matches!(name, Value::Deferred(DeferredValue::Access(_))));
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
fn pre_apply_records_dsl_attributes() {
    let m = make_managed("a", &[("value", s("hello"))]);
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs::<
        crate::resource::UnexpandedDependencyFields,
    > {
        managed: &[m],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let view = bindings.get("a").expect("binding present");
    crate::assert_differ_eq!(view.get("value"), Some(&(s("hello")).to_snapshot()));
}

#[test]
fn pre_apply_merges_state_for_missing_dsl_keys() {
    // DSL has `dsl_only`; state has `state_only` and the same `dsl_only`.
    // DSL wins on collision (pre-apply: trust the DSL).
    let m = make_managed("a", &[("dsl_only", s("from_dsl"))]);

    let mut state_attrs: HashMap<String, Value> = HashMap::new();
    state_attrs.insert("dsl_only".into(), s("from_state_should_be_ignored"));
    state_attrs.insert("state_only".into(), s("from_state"));
    let mut current_states = HashMap::new();
    current_states.insert(m.id.clone(), State::existing(m.id.clone(), state_attrs));

    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &[m],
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
    let view = bindings.get("a").expect("binding present");
    crate::assert_differ_eq!(view.get("dsl_only"), Some(&(s("from_dsl")).to_snapshot()));
    crate::assert_differ_eq!(
        view.get("state_only"),
        Some(&(s("from_state")).to_snapshot())
    );
}

#[test]
fn pre_apply_skips_resources_without_binding() {
    let mut m = make_managed("a", &[("k", s("v"))]);
    m.binding = None;
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &[m],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    assert!(bindings.get("a").is_none());
}

#[test]
fn pre_apply_composition_is_complete_for_coalesce_absence() {
    let composition = make_virtual("module", &[("present", s("value"))]);
    let bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &[] as &[Resource],
        compositions: &[composition],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let fallback = s("fallback");
    let expression = Value::Deferred(DeferredValue::Coalesce {
        value: Box::new(Value::root_resource_ref("module", "missing", Vec::new())),
        default: Box::new(fallback.clone()),
    });

    crate::assert_differ_eq!(
        crate::validation::deferred_types::with_session_for_test(
            &crate::parser::LoadedProviderContext::empty_for_test(),
            |session| resolve_ref_value_status(&expression, &bindings, session)
        ),
        Ok(ValueResolution::Present(fallback)),
        "a composition is fully authored, so a missing attribute is definitive absence",
    );
}

#[test]
fn add_compositions_layers_on_top_of_resources() {
    let managed = make_managed("a", &[("value", s("from_managed"))]);
    let mut bindings =
        ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs::<
            crate::resource::UnexpandedDependencyFields,
        > {
            managed: &[managed],
            compositions: &[],
            managed_current: &HashMap::new(),
            data_source_values: &crate::data_source_value::DataSourceValues::empty(),
            remote_bindings: &Default::default(),
            wait_aliases: &[],
        });
    assert!(bindings.get("a").is_some());

    let virt = make_virtual("v", &[("role_arn", s("post_apply_arn"))]);
    bindings
        .layer_live_compositions_post_apply(&[virt])
        .expect("layer_live_compositions_post_apply");

    // Both bindings present after layering.
    assert!(bindings.get("a").is_some());
    let v_view = bindings.get("v").expect("composition binding present");
    crate::assert_differ_eq!(
        v_view.get("role_arn"),
        Some(&(s("post_apply_arn")).to_snapshot())
    );
}

#[test]
fn add_compositions_overwrites_same_name_resource_binding() {
    // If a composition happens to share a binding name with a managed one,
    // layer_live_compositions_post_apply lands later → the composition wins. This is the
    // "post-apply view layers on the pre-apply view" semantic.
    let managed = make_managed("rd", &[("v", s("pre_apply"))]);
    let mut bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &[managed],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    let virt = make_virtual("rd", &[("v", s("post_apply"))]);
    bindings
        .layer_live_compositions_post_apply(&[virt])
        .expect("layer_live_compositions_post_apply");

    let view = bindings.get("rd").expect("rd binding present");
    crate::assert_differ_eq!(view.get("v"), Some(&(s("post_apply")).to_snapshot()));
}

#[test]
fn add_compositions_skips_unbound() {
    let mut virt = make_virtual("v", &[("k", s("x"))]);
    virt.binding = None;
    let mut bindings = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: &[] as &[Resource],
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    bindings
        .layer_live_compositions_post_apply(&[virt])
        .expect("layer_live_compositions_post_apply");
    assert!(bindings.get("v").is_none());
}

#[test]
fn managed_plus_virtual_layering() {
    // carina#3181: managed resources and composition resources are
    // separate typestates. `pre_apply` builds the pre-apply view
    // from all kinds (managed + composition + data_sources). This test
    // exercises the *increment* path used by `state_writeback`:
    // build via `pre_apply` with `compositions: &[]`, then layer them
    // on top via `layer_live_compositions_post_apply` after re-resolution.
    let managed = make_managed("a", &[("value", s("hello"))]);
    let virt = make_virtual("v", &[("forwarded", s("via_virtual"))]);

    let mut typed = ResolvedBindings::pre_apply_live(crate::binding_index::LivePreApplyInputs {
        managed: std::slice::from_ref(&managed),
        compositions: &[],
        managed_current: &HashMap::new(),
        data_source_values: &crate::data_source_value::DataSourceValues::empty(),
        remote_bindings: &Default::default(),
        wait_aliases: &[],
    });
    typed
        .layer_live_compositions_post_apply(std::slice::from_ref(&virt))
        .expect("layer_live_compositions_post_apply");

    crate::assert_differ_eq!(
        typed.get("a").and_then(|m| m.get("value")),
        Some(&(s("hello")).to_snapshot()),
        "managed binding mismatch",
    );
    crate::assert_differ_eq!(
        typed.get("v").and_then(|m| m.get("forwarded")),
        Some(&(s("via_virtual")).to_snapshot()),
        "composition binding mismatch",
    );
}
