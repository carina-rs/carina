use super::*;
use crate::parser::{ForBinding, SourceSpan};
use crate::resource::{
    CompositionCallPath, LegacyLoopAddress, LoopKind, LoopSource, ModuleInstanceScope,
    PersistedDirectives, UnboundLoopTemplate, Value, absolute_binding_address_for_test as binding,
};
use std::path::Path;

fn id(name: &str, instance: Option<&str>) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        crate::resource::ResourceIdentity::try_from(name.to_owned()).unwrap(),
        instance.map(str::to_owned),
    )
}

fn resource(name: &str, instance: Option<&str>, setting: Option<bool>) -> Resource {
    let mut resource = Resource::from_id(id(name, instance).into_inner());
    if let Some(setting) = setting {
        resource.directives.set_prevent_destroy(setting);
    }
    resource
}

fn moves(pairs: &[(&str, &str)]) -> ResolvedMovePairs {
    let mut plan = crate::plan::Plan::new();
    for (from, to) in pairs {
        plan.add(crate::effect::Effect::Move(
            crate::effect::MoveEdge::for_test(id(from, None), id(to, None), None),
        ));
    }
    ResolvedMovePairs::from_saved_plan(plan.move_effects())
}

fn template(
    bound: Option<&str>,
    module: Option<&str>,
    instance: Option<&str>,
    setting: Option<bool>,
) -> DeferredForExpression {
    template_at(bound, module, instance, setting, "main.crn", 7)
}

fn template_at(
    bound: Option<&str>,
    module: Option<&str>,
    instance: Option<&str>,
    setting: Option<bool>,
    file: &str,
    line: usize,
) -> DeferredForExpression {
    let target = match bound {
        Some(name) => DeferredForTarget::bound(binding(name)).unwrap(),
        None => DeferredForTarget::Unbound {
            template: UnboundLoopTemplate::new(
                LoopSource::authored(
                    Path::new(file),
                    SourceSpan::dummy(),
                    "for x in g.generated_strings",
                    LoopKind::For,
                ),
                LegacyLoopAddress::new("_for0"),
            ),
        },
    };
    let mut resource = Resource::<ModuleSource, LoopSlot>::pending_with_provider(
        "mock",
        "test.resource",
        instance.map(str::to_owned),
    );
    let mut directives = Directives::<AbsoluteBindingAddress>::default();
    if let Some(setting) = setting {
        directives.set_prevent_destroy(setting);
    }
    resource.directives = directives.into_loop_template();
    resource.module_source = Some(match module {
        None => ModuleSource::Root,
        Some(path) => {
            let address = decompose_binding_address(path).unwrap();
            let outer = address
                .candidate_ancestors()
                .find(|ancestor| path.as_bytes().get(ancestor.len()) == Some(&b'.'))
                .unwrap_or(path);
            ModuleSource::expanded_module(
                "fixture",
                outer,
                ModuleInstanceScope::for_call("fixture", Some(path), path),
                CompositionCallPath::default(),
            )
        }
    });
    DeferredForExpression::new(
        Some(file.to_owned()),
        line,
        "for x in g.generated_strings".to_owned(),
        target,
        Value::root_resource_ref("g", "generated_strings", Vec::new()),
        ForBinding::Simple("x".to_owned()),
        resource,
    )
}

const UNKNOWN_SETTING: &str = "lookup({ keep = true }, x, false)";

fn template_with_setting(bound: bool, setting: &str) -> DeferredForExpression {
    let context = crate::parser::ProviderContext::new(crate::EnvironmentSnapshot::empty());
    let binding = if bound { "let cs = " } else { "" };
    let file = crate::parser::parse(
        &format!(
            "let g = mock.test.deferred_source {{ name = 'g' }}\n{binding}for (_, x) in g.generated_strings {{ mock.test.resource {{ name = x directives {{ prevent_destroy = {setting} }} }} }}"
        ),
        &context,
    )
    .unwrap()
    .into_expanded(&SchemaRegistry::new(), &context)
    .unwrap();
    let [template] = file.deferred_for_expressions().as_slice() else {
        panic!("expected exactly one retained loop");
    };
    assert_eq!(
        matches!(
            template
                .template_resource()
                .as_resource()
                .directives
                .template_prevent_destroy_setting(),
            LoopDirective::PerElement(_)
        ),
        setting == UNKNOWN_SETTING,
    );
    template.clone()
}

fn protections(
    resources: &[Resource],
    templates: &[DeferredForExpression],
    moves: &ResolvedMovePairs,
    schemas: &SchemaRegistry,
) -> DeclaredProtections {
    DeclaredProtections::new(
        resources,
        templates,
        moves,
        &crate::identifier::OtherInstanceMatches::empty(),
        schemas,
    )
}

fn judge_configuration(
    resources: &[Resource],
    templates: &[DeferredForExpression],
) -> DeclaredProtections {
    protections(resources, templates, &moves(&[]), &SchemaRegistry::new())
}

fn permit(
    protections: &DeclaredProtections,
    row: &ResolvedResourceId,
    recorded_binding: Option<&AbsoluteBindingAddress>,
    recorded: PersistedDirectives,
) -> Result<DeletableRow, RowDeletionProtection> {
    protections.deletion_permit(
        &orphan(row, recorded_binding, &recorded),
        &SchemaRegistry::new(),
    )
}

fn orphan(
    row: &ResolvedResourceId,
    recorded_binding: Option<&AbsoluteBindingAddress>,
    recorded: &PersistedDirectives,
) -> Orphan {
    let state = crate::resource::State::<NoPlaceholder>::existing(row.as_inner().clone(), [])
        .with_identifier("stored-id");
    Orphan::from_state(state, recorded_binding.cloned(), recorded.clone())
}

#[test]
fn other_instance_adds_protection_without_claiming_the_row() {
    let declared = resource("a", Some("east"), Some(true));
    let judgement = judge_configuration(&[declared], &[]);
    let row = id("a", None);
    let protection = judgement.for_row(&row, Some(&binding("a"))).unwrap();
    assert_eq!(protection.source, PreventDestroySource::ExplicitDirective);
    assert!(
        matches!(protection.reason, DeclaredProtectionReason::OtherInstance { declared } if declared == id("a", Some("east")))
    );
    assert!(
        judgement
            .claims(&StateRowAddress::from_resolved(row.clone()))
            .is_empty()
    );
    assert!(matches!(
        permit(&judgement, &row, None, PersistedDirectives::default()),
        Err(RowDeletionProtection::Declared(_))
    ));
}

fn renamed_instance_judgement(
    settings: &[Option<bool>],
    schema_default: bool,
    exact: Option<bool>,
) -> (DeclaredProtections, SchemaRegistry, ResolvedResourceId) {
    use crate::identifier::{
        self, IdentityEvaluationContext, InstanceMatching, OtherInstanceMatches, StateBlockClaims,
    };
    use std::collections::HashMap;
    let mut schema = crate::schema::ResourceSchema::new("test.resource").attribute(
        crate::schema::AttributeSchema::optional("name", crate::schema::AttributeType::string())
            .create_only()
            .build(),
    );
    if schema_default {
        schema = schema.default_prevent_destroy();
    }
    let mut schemas = SchemaRegistry::new();
    schemas.insert("mock", schema.validate().unwrap());
    let row = id("old", None);
    let name = Value::Concrete(crate::resource::ConcreteValue::String("a".into()));
    let mut resources: Vec<_> = settings
        .iter()
        .enumerate()
        .map(|(index, setting)| {
            let address = format!("test_resource_{index:016x}");
            resource(&address, Some("east"), *setting).with_attribute("name", name.clone())
        })
        .collect();
    if let Some(setting) = exact {
        resources.push(resource("old", None, Some(setting)));
    }
    let moves = moves(&[]);
    let state_row = crate::state_document::StateRowId::for_test(row.clone());
    let attributes = BTreeMap::from([("name".to_owned(), name)]);
    let entry = identifier::AnonymousIdStateInfo::try_from_state_row(
        &state_row,
        &moves,
        schemas
            .get("mock", "test.resource", SchemaKind::Resource)
            .unwrap()
            .schema(),
        &attributes,
        &HashMap::new(),
    )
    .unwrap();
    let claims = StateBlockClaims::empty();
    let (_, comparison) =
        crate::provider::comparison_fixture_for_test(&schemas, resources.iter().map(|r| &r.id));
    let evidence = OtherInstanceMatches::detect(&resources[..settings.len()], |resource| {
        identifier::reconcile_anonymous_identifiers(
            std::slice::from_ref(resource),
            &[],
            IdentityEvaluationContext {
                schemas: &schemas,
                provider_context: &crate::parser::ProviderContext::new(
                    crate::EnvironmentSnapshot::empty(),
                ),
                instance_matching: InstanceMatching::Any,
            },
            &comparison,
            &|provider, resource_type| {
                claims.screen_entries(
                    provider,
                    resource_type,
                    [entry.clone()],
                    identifier::AnonymousIdStateInfo::name,
                )
            },
            &|_| Vec::new(),
            &claims,
        )
    })
    .unwrap();
    assert!(evidence.get(&row).is_some());
    (
        DeclaredProtections::new(
            &resources,
            std::iter::empty::<&DeferredForExpression>(),
            &moves,
            &evidence,
            &schemas,
        ),
        schemas,
        row,
    )
}

#[test]
fn renamed_other_instance_evidence_is_additive_and_prefers_explicit_then_declaration_order() {
    for schema_default in [false, true] {
        for (settings, expected) in [
            (&[None][..], schema_default.then_some(0)),
            (&[Some(false)], None),
            (&[Some(true)], Some(0)),
            (&[Some(true), Some(false)], Some(0)),
            (&[Some(false), Some(true)], Some(1)),
            (&[None, Some(true)], Some(1)),
            (&[Some(true), None], Some(0)),
            (&[None, Some(false)], schema_default.then_some(0)),
            (&[Some(false), None], schema_default.then_some(1)),
            (&[None, None], schema_default.then_some(0)),
            (&[Some(true), Some(true)], Some(0)),
        ] {
            let (judgement, schemas, row) =
                renamed_instance_judgement(settings, schema_default, None);
            assert!(
                judgement
                    .claims(&StateRowAddress::from_resolved(row.clone()))
                    .is_empty()
            );
            let result = judgement.deletion_permit(
                &orphan(
                    &row,
                    Some(&binding("old")),
                    &PersistedDirectives::default().with_prevent_destroy(false),
                ),
                &schemas,
            );
            assert_eq!(result.is_err(), expected.is_some());
            if expected.is_none() {
                assert_eq!(
                    judgement
                        .deletion_permit(
                            &orphan(
                                &row,
                                None,
                                &PersistedDirectives::default().with_prevent_destroy(true)
                            ),
                            &schemas
                        )
                        .unwrap_err(),
                    RowDeletionProtection::Existing(PreventDestroySource::ExplicitDirective),
                );
            }
            if let Some(expected) = expected {
                let Err(RowDeletionProtection::Declared(protection)) = result else {
                    panic!("expected protection from a matching declaration");
                };
                assert_eq!(
                    protection.reason,
                    DeclaredProtectionReason::OtherNameAndInstance {
                        declared: id(&format!("test_resource_{expected:016x}"), Some("east")),
                    }
                );
                assert_eq!(
                    protection.source,
                    if settings[expected] == Some(true) {
                        PreventDestroySource::ExplicitDirective
                    } else {
                        PreventDestroySource::SchemaDefault
                    }
                );
            }
        }
    }
    let (judgement, schemas, row) = renamed_instance_judgement(&[Some(true)], false, Some(false));
    assert!(judgement.for_row(&row, None).is_none());
    let recorded = PersistedDirectives::default().with_prevent_destroy(true);
    assert!(
        judgement
            .deletion_permit(&orphan(&row, None, &recorded), &schemas)
            .is_ok()
    );
}

#[test]
fn renamed_other_instance_messages_have_true_ways_out_for_recorded_and_default_protection() {
    for schema_default in [false, true] {
        let (judgement, schemas, row) = renamed_instance_judgement(
            &[if schema_default { None } else { Some(true) }],
            schema_default,
            None,
        );
        for recorded in [false, true] {
            let directives = if schema_default && recorded {
                PersistedDirectives::default()
            } else {
                PersistedDirectives::default().with_prevent_destroy(recorded)
            };
            let Err(RowDeletionProtection::Declared(protection)) =
                judgement.deletion_permit(&orphan(&row, None, &directives), &schemas)
            else {
                panic!("expected the other-instance declaration diagnostic");
            };
            for context in [ProtectionContext::Plan, ProtectionContext::Destroy] {
                let text = protection.message(context, Path::new("."));
                assert!(text.contains("looks like the same resource under a new name and another provider instance (`east`, was `default`)"), "{text}");
                assert!(text.contains("To keep it: change the provider instance back to `default`, undo any other change that would replace it, and apply; carina then moves it to the new name."), "{text}");
                let opt_out = if schema_default {
                    "set prevent_destroy = false"
                } else {
                    "remove prevent_destroy"
                };
                let restore = if schema_default {
                    "remove `prevent_destroy = false` again"
                } else {
                    "add prevent_destroy again"
                };
                let remedy = if recorded {
                    format!(
                        "change the provider instance back to `default`, {opt_out} and apply; then change the provider instance and apply; then {restore}."
                    )
                } else {
                    format!(
                        "{opt_out} and apply (this deletes the existing resource and creates a new one), then {restore}."
                    )
                };
                assert!(
                    text.ends_with(&format!("To delete it, because you want to move it or because it is a different resource: {remedy}")),
                    "{text}"
                );
                assert_eq!(
                    text.contains("has prevent_destroy"),
                    !schema_default,
                    "{text}"
                );
                assert!(!text.contains("--force"), "{text}");
            }
        }
    }
}

#[test]
fn an_exact_unprotected_declaration_replaces_recorded_protection() {
    let judgement = judge_configuration(
        &[
            resource("a", None, Some(false)),
            resource("a", Some("east"), Some(true)),
        ],
        &[],
    );
    let row = id("a", None);
    assert!(judgement.for_row(&row, None).is_none());
    assert!(
        permit(
            &judgement,
            &row,
            None,
            PersistedDirectives::default().with_prevent_destroy(true)
        )
        .is_ok()
    );
}

#[test]
fn an_unprotected_other_instance_never_replaces_recorded_protection() {
    let judgement = judge_configuration(&[resource("a", Some("east"), Some(false))], &[]);
    let row = id("a", None);
    assert!(judgement.for_row(&row, None).is_none());
    assert_eq!(
        permit(
            &judgement,
            &row,
            None,
            PersistedDirectives::default().with_prevent_destroy(true)
        )
        .unwrap_err(),
        RowDeletionProtection::Existing(PreventDestroySource::ExplicitDirective)
    );
}

#[test]
fn loop_protection_never_claims_a_row_or_removes_its_recorded_protection() {
    let row = id("old", None);
    for setting in [None, Some(false), Some(true)] {
        let judgement = judge_configuration(&[], &[template(None, None, None, setting)]);
        assert_eq!(judgement.claimed_addresses().count(), 0);
        assert!(
            permit(
                &judgement,
                &row,
                None,
                PersistedDirectives::default().with_prevent_destroy(true)
            )
            .is_err()
        );
    }
}

#[test]
fn recorded_protection_takes_precedence_over_all_loop_and_move_reasons() {
    for recorded_source in [
        PreventDestroySource::ExplicitDirective,
        PreventDestroySource::SchemaDefault,
    ] {
        let mut schemas = SchemaRegistry::new();
        schemas.insert(
            "mock",
            crate::schema::ResourceSchema::new("test.resource")
                .default_prevent_destroy()
                .validate()
                .unwrap(),
        );
        let recorded = match recorded_source {
            PreventDestroySource::ExplicitDirective => {
                PersistedDirectives::default().with_prevent_destroy(true)
            }
            PreventDestroySource::SchemaDefault => PersistedDirectives::default(),
        };
        for (bound, name, recorded_binding) in [
            (Some("cs"), "cs[0]", Some(binding("cs[0]"))),
            (None, "old", None),
            (Some("cs"), "old", None),
        ] {
            let judgement = protections(
                &[],
                &[template(bound, None, Some("east"), Some(true))],
                &moves(&[]),
                &schemas,
            );
            let row = id(name, None);
            let reason = judgement
                .for_row(&row, recorded_binding.as_ref())
                .unwrap()
                .reason;
            assert!(matches!(
                (bound, name, reason),
                (Some(_), "cs[0]", DeclaredProtectionReason::LoopChild { .. })
                    | (None, _, DeclaredProtectionReason::PossibleLoopChild { .. })
                    | (
                        Some(_),
                        "old",
                        DeclaredProtectionReason::FormerlyUnboundLoopChild { .. }
                    )
            ));
            assert_eq!(
                judgement
                    .deletion_permit(
                        &orphan(&row, recorded_binding.as_ref(), &recorded),
                        &schemas
                    )
                    .unwrap_err(),
                RowDeletionProtection::Existing(recorded_source),
            );
        }

        let judgement = protections(
            &[
                resource("middle", None, Some(false)),
                resource("new", None, Some(true)),
            ],
            &[],
            &moves(&[("old", "middle"), ("middle", "new")]),
            &schemas,
        );
        for instance in [None, Some("east")] {
            let row = id("old", instance);
            assert!(matches!(
                judgement.for_row(&row, None).unwrap().reason,
                DeclaredProtectionReason::MoveConnected { .. }
            ));
            assert_eq!(
                judgement
                    .deletion_permit(&orphan(&row, None, &recorded), &schemas)
                    .unwrap_err(),
                RowDeletionProtection::Existing(recorded_source),
            );
        }
    }
}

#[test]
fn renaming_a_resource_binding_does_not_protect_its_old_row() {
    let judgement = judge_configuration(&[resource("b", None, Some(true))], &[]);
    let row = id("a", None);
    assert!(judgement.for_row(&row, Some(&binding("a"))).is_none());
    assert!(
        permit(
            &judgement,
            &row,
            Some(&binding("a")),
            PersistedDirectives::default()
        )
        .is_ok()
    );
}

#[test]
fn moves_add_protection_on_other_instances_without_widening_the_connected_group() {
    let judgement = protections(
        &[
            resource("new", None, Some(true)),
            resource("middle", None, Some(false)),
        ],
        &[],
        &moves(&[("old", "middle"), ("middle", "new"), ("unrelated", "other")]),
        &SchemaRegistry::new(),
    );
    for name in ["old", "middle", "new"] {
        for instance in [None, Some("east")] {
            let row = id(name, instance);
            assert!(judgement.for_row(&row, None).is_some(), "{row}");
            assert!(
                permit(&judgement, &row, None, PersistedDirectives::default()).is_err(),
                "{row}"
            );
        }
    }
    assert!(matches!(
        judgement
            .for_row(&id("old", Some("east")), None)
            .unwrap()
            .reason,
        DeclaredProtectionReason::MoveConnected { .. }
    ));
    assert!(judgement.for_row(&id("unrelated", None), None).is_none());
    assert_eq!(judgement.claimed_addresses().count(), 2);
}

#[test]
fn bound_templates_protect_only_direct_children_ignoring_instance() {
    let judgement = judge_configuration(
        &[],
        &[template(Some("m.cs"), Some("m"), Some("east"), Some(true))],
    );
    for name in ["m.cs[0]", "m.cs['a.b']", "m.cs[\"a.b\"]"] {
        assert!(matches!(
            judgement
                .for_row(&id(name, None), Some(&binding(name)))
                .unwrap()
                .reason,
            DeclaredProtectionReason::LoopChild { .. }
        ));
    }
    for name in ["m.cs[0].nested", "m.cs[?]", "m.other[0]", "other.cs[0]"] {
        assert!(
            judgement
                .for_row(&id(name, None), Some(&binding(name)))
                .is_none(),
            "{name}"
        );
    }
}

#[test]
fn unbound_templates_include_rows_with_recorded_bindings() {
    let judgement = judge_configuration(&[], &[template(None, None, Some("east"), Some(true))]);
    for recorded_binding in [None, Some(binding("old[0]"))] {
        assert!(matches!(
            judgement
                .for_row(&id("old[0]", None), recorded_binding.as_ref())
                .unwrap()
                .reason,
            DeclaredProtectionReason::PossibleLoopChild { .. }
        ));
    }
}

#[test]
fn formerly_unbound_detection_uses_the_recorded_binding_and_not_the_identity() {
    let judgement =
        judge_configuration(&[], &[template(Some("ds"), None, Some("east"), Some(true))]);
    for name in ["resource_hash", "cs[0]", "cs['a.b']"] {
        assert!(matches!(
            judgement.for_row(&id(name, None), None).unwrap().reason,
            DeclaredProtectionReason::FormerlyUnboundLoopChild { .. }
        ));
        assert!(
            judgement
                .for_row(&id(name, None), Some(&binding(name)))
                .is_none(),
            "a renamed let must not acquire protection: {name}"
        );
    }
}

#[test]
fn module_membership_uses_checked_address_segments() {
    for (module, child, outsiders) in [
        (None, "cs['a.b']", vec!["m.cs[0]", "m[0].cs[0]"]),
        (
            Some("m"),
            "m.cs[0]",
            vec!["cs[0]", "mm.cs[0]", "m.inner.cs[0]", "m[0].cs[0]"],
        ),
        (
            Some("m.inner"),
            "m.inner.cs[0]",
            vec!["m.cs[0]", "m.inner2.cs[0]", "m.inner.deep.cs[0]"],
        ),
        (
            Some("m[0]"),
            "m[0].cs[0]",
            vec!["m.cs[0]", "m[1].cs[0]", "m[0].inner.cs[0]"],
        ),
        (
            Some("m['a.b']"),
            "m['a.b'].cs['c.d']",
            vec!["m['a'].b.cs[0]", "m['a.b'].inner.cs[0]"],
        ),
        (
            Some("m[\"a.b\"].n[2]"),
            "m[\"a.b\"].n[2].cs[0]",
            vec!["m[\"a.b\"].n[3].cs[0]", "m[\"a.b\"].cs[0]"],
        ),
    ] {
        let judgement =
            judge_configuration(&[], &[template(None, module, Some("east"), Some(true))]);
        assert!(
            judgement
                .for_row(&id(child, None), Some(&binding(child)))
                .is_some(),
            "{module:?}: {child}"
        );
        for &outsider in &outsiders {
            assert!(
                judgement
                    .for_row(&id(outsider, None), Some(&binding(outsider)))
                    .is_none(),
                "{module:?}: {outsider}"
            );
        }
    }
}

#[test]
fn nested_loops_compare_only_the_outer_instance_for_rows_without_a_binding() {
    for outer in [
        "o",
        "m[0]",
        "m['a.b']",
        "m[\"a.b\"]",
        "outer_0123456789abcdef",
    ] {
        let module = format!("{outer}.i[0].inner['c.d']");
        let row = id(&format!("{outer}.mock_test_resource_12345678"), None);
        for bound in [None, Some(format!("{module}.cs"))] {
            let deferred = template(bound.as_deref(), Some(&module), None, Some(true));
            let judgement = judge_configuration(&[], &[deferred]);
            let protection = judgement.for_row(&row, None).expect(&module);
            assert!(matches!(
                (&bound, &protection.reason),
                (None, DeclaredProtectionReason::PossibleLoopChild { .. })
                    | (
                        Some(_),
                        DeclaredProtectionReason::FormerlyUnboundLoopChild { .. }
                    )
            ));
            assert!(permit(&judgement, &row, None, PersistedDirectives::default()).is_err());
            let text = protection.message(ProtectionContext::Destroy, Path::new("."));
            assert!(
                text.contains("cannot tell whether the for created this resource"),
                "{text}"
            );
            assert!(text.contains("may protect it"), "{text}");
            assert!(!text.contains("moves it to the new name"), "{text}");
            assert!(
                judgement
                    .for_row(&row, Some(&binding(row.identity_str())))
                    .is_none()
            );
            let sibling = format!("{outer}.sibling.old");
            assert!(judgement.for_row(&id(&sibling, None), None).is_some());
            assert!(
                judgement
                    .for_row(&id(&sibling, None), Some(&binding(&sibling)))
                    .is_none()
            );
            for outsider in [
                "p.mock_test_resource_12345678",
                "mock_test_resource_12345678",
                "m[1].mock_test_resource_12345678",
                "m['a'].b.mock_test_resource_12345678",
            ] {
                assert!(
                    judgement.for_row(&id(outsider, None), None).is_none(),
                    "{module}: {outsider}"
                );
            }
        }
    }
}

#[test]
fn protecting_deferred_destinations_protect_every_row_of_the_move_group() {
    for setting in ["true", UNKNOWN_SETTING] {
        let deferred = template_with_setting(true, setting);
        let judgement = protections(
            &[
                resource("middle", None, Some(false)),
                resource("other", None, Some(false)),
            ],
            &[deferred],
            &moves(&[
                ("old", "middle"),
                ("middle", "cs[0]"),
                ("unrelated", "other"),
            ]),
            &SchemaRegistry::new(),
        );
        for name in ["old", "middle", "cs[0]"] {
            for instance in [None, Some("east")] {
                for recorded in [None, Some(false)] {
                    let row = id(name, instance);
                    let recorded_binding = binding(name);
                    let result = permit(
                        &judgement,
                        &row,
                        Some(&recorded_binding),
                        recorded.map_or_else(PersistedDirectives::default, |value| {
                            PersistedDirectives::default().with_prevent_destroy(value)
                        }),
                    );
                    if setting == UNKNOWN_SETTING && recorded == Some(false) {
                        assert!(result.is_ok(), "{name}: {result:?}");
                        continue;
                    }
                    let Err(RowDeletionProtection::Declared(protection)) = result else {
                        panic!("{setting}: {name} must be protected: {result:?}");
                    };
                    assert!(
                        matches!(&protection.reason, DeclaredProtectionReason::MoveConnected { declared, .. } if declared == &id("cs[0]", None))
                    );
                    assert_eq!(protection.setting_is_unknown(), setting == UNKNOWN_SETTING);
                    for context in [ProtectionContext::Destroy, ProtectionContext::Plan] {
                        let text = protection.message(context, Path::new("."));
                        assert!(text.contains("`moved` block"), "{text}");
                        assert!(text.contains("mock.test.resource.cs[0]"), "{text}");
                        if setting == UNKNOWN_SETTING {
                            assert!(text.contains("the list and the value of prevent_destroy in its body are not known until apply"), "{text}");
                            assert!(
                                text.contains(
                                    "write `prevent_destroy = false` directly in the for body"
                                ),
                                "{text}"
                            );
                            assert!(!text.contains("which has prevent_destroy"), "{text}");
                        }
                    }
                    assert_eq!(
                        RowDeletionProtection::Declared(protection).resolved_source(),
                        (setting == "true").then_some(PreventDestroySource::ExplicitDirective)
                    );
                }
            }
        }
        assert!(judgement.for_row(&id("unrelated", None), None).is_none());
        assert!(judgement.for_row(&id("other", None), None).is_none());
        assert_eq!(judgement.claimed_addresses().count(), 2);
    }
}

#[test]
fn unknown_move_protection_cannot_hide_another_protecting_loop() {
    let unknown = template_with_setting(true, UNKNOWN_SETTING);
    let known = template_with_setting(true, "true");
    for templates in [[unknown.clone(), known.clone()], [known, unknown]] {
        let judgement = protections(
            &[],
            &templates,
            &moves(&[("old", "cs[0]")]),
            &SchemaRegistry::new(),
        );
        let Err(RowDeletionProtection::Declared(protection)) = permit(
            &judgement,
            &id("old", None),
            Some(&binding("old")),
            PersistedDirectives::default().with_prevent_destroy(false),
        ) else {
            panic!("known true must protect the moved row despite its recorded false");
        };
        assert!(!protection.setting_is_unknown());
        assert!(matches!(
            protection.reason,
            DeclaredProtectionReason::MoveConnected { .. }
        ));
    }
}

#[test]
fn deferred_move_destinations_resolve_defaults_and_explicit_opt_out() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        crate::schema::ResourceSchema::new("test.resource")
            .default_prevent_destroy()
            .validate()
            .unwrap(),
    );
    for setting in [None, Some(false)] {
        let judgement = protections(
            &[],
            &[template(Some("cs"), None, None, setting)],
            &moves(&[("old", "cs[0]")]),
            &schemas,
        );
        let result = judgement.deletion_permit(
            &orphan(
                &id("old", None),
                Some(&binding("old")),
                &PersistedDirectives::default().with_prevent_destroy(false),
            ),
            &schemas,
        );
        if setting.is_none() {
            let Err(RowDeletionProtection::Declared(protection)) = result else {
                panic!("the destination's default protection must protect the source");
            };
            assert_eq!(protection.source, PreventDestroySource::SchemaDefault);
            assert!(matches!(
                protection.reason,
                DeclaredProtectionReason::MoveConnected { .. }
            ));
            let text = protection.message(ProtectionContext::Destroy, Path::new("."));
            assert!(
                text.contains("protected from destruction by default"),
                "{text}"
            );
            assert!(
                text.contains("set prevent_destroy = false in the for body"),
                "{text}"
            );
        } else {
            assert!(result.is_ok(), "{result:?}");
        }
    }
}

#[test]
fn a_move_group_declaration_on_another_instance_does_not_describe_a_replacement() {
    let judgement = protections(
        &[
            resource("new", None, Some(false)),
            resource("old", Some("east"), Some(true)),
        ],
        &[],
        &moves(&[("old", "new")]),
        &SchemaRegistry::new(),
    );
    for name in ["old", "new"] {
        let Err(RowDeletionProtection::Declared(protection)) = permit(
            &judgement,
            &id(name, None),
            Some(&binding(name)),
            PersistedDirectives::default(),
        ) else {
            panic!("the other declaration must protect every row of the move group");
        };
        assert!(matches!(
            protection.reason,
            DeclaredProtectionReason::MoveConnected { .. }
        ));
        for context in [ProtectionContext::Destroy, ProtectionContext::Plan] {
            let text = protection.message(context, Path::new("."));
            assert!(
                text.contains(
                    "mock.test.resource.old (provider instance `east`), which has prevent_destroy"
                ),
                "{text}"
            );
            assert!(
                text.contains(
                    "To delete it on purpose: remove prevent_destroy on that declaration."
                ),
                "{text}"
            );
            assert!(!text.contains("continuing would delete"), "{text}");
            assert!(!text.contains("creates a new one"), "{text}");
            if name == "old" {
                assert!(text.contains("the address is also declared by"), "{text}");
            }
        }
    }
}

#[test]
fn another_provider_or_type_is_never_a_loop_child() {
    let judgement = judge_configuration(
        &[],
        &[
            template(None, None, None, Some(true)),
            template(Some("cs"), None, None, Some(true)),
        ],
    );
    for (provider, kind) in [("other", "test.resource"), ("mock", "test.other")] {
        let row = ResolvedResourceId::with_provider_identity(provider, kind, "cs[0]", None);
        assert!(judgement.for_row(&row, None).is_none());
    }
}

#[test]
fn any_other_declaration_stands_for_the_row_even_without_protection() {
    for declarations in [
        vec![resource("old", None, Some(false))],
        vec![resource("old", Some("east"), Some(false))],
    ] {
        let judgement = judge_configuration(
            &declarations,
            &[
                template(None, None, None, Some(true)),
                template(Some("cs"), None, None, Some(true)),
            ],
        );
        assert!(judgement.for_row(&id("old", None), None).is_none());
    }
    let judgement = judge_configuration(
        &[],
        &[
            template(None, None, None, Some(true)),
            template(Some("cs"), None, Some("east"), Some(false)),
        ],
    );
    assert!(judgement.for_row(&id("cs[0]", None), None).is_none());
}

#[test]
fn an_undeclared_move_destination_does_not_hide_a_possible_loop_child() {
    for (bound, destination) in [(Some("cs"), "cz[0]"), (None, "nothing")] {
        let judgement = protections(
            &[],
            &[template(bound, None, None, Some(true))],
            &moves(&[("old", destination)]),
            &SchemaRegistry::new(),
        );
        for instance in [None, Some("east")] {
            let row = id("old", instance);
            let Err(RowDeletionProtection::Declared(protection)) =
                permit(&judgement, &row, None, PersistedDirectives::default())
            else {
                panic!("an undeclared destination must not exempt {row} from loop protection");
            };
            assert!(matches!(
                (bound, &protection.reason),
                (None, DeclaredProtectionReason::PossibleLoopChild { .. })
                    | (
                        Some(_),
                        DeclaredProtectionReason::FormerlyUnboundLoopChild { .. }
                    )
            ));
        }
    }
}

#[test]
fn a_move_chain_with_a_declared_end_represents_every_endpoint() {
    for expanded in [false, true] {
        for protected in [false, true] {
            let resources = if expanded {
                vec![resource("cs[0]", Some("east"), Some(protected))]
            } else {
                Vec::new()
            };
            let mut templates = vec![template(None, None, None, Some(true))];
            if !expanded {
                templates.push(template(Some("cs"), None, Some("east"), Some(protected)));
            }
            let judgement = protections(
                &resources,
                &templates,
                &moves(&[("old", "middle"), ("middle", "cs[0]")]),
                &SchemaRegistry::new(),
            );
            for name in ["old", "middle", "cs[0]"] {
                let result = permit(
                    &judgement,
                    &id(name, None),
                    None,
                    PersistedDirectives::default(),
                );
                if protected {
                    let Err(RowDeletionProtection::Declared(protection)) = result else {
                        panic!("the declared end must protect {name}");
                    };
                    assert!(matches!(
                        protection.reason,
                        DeclaredProtectionReason::MoveConnected { .. }
                    ));
                } else {
                    assert!(result.is_ok(), "{name}: {result:?}");
                }
            }
        }
    }
}

#[test]
fn a_move_chain_without_any_declared_address_does_not_represent_its_rows() {
    for bound in [None, Some("cs")] {
        let judgement = protections(
            &[resource("declared", None, Some(false))],
            &[template(bound, None, None, Some(true))],
            &moves(&[
                ("old", "middle"),
                ("middle", "nothing"),
                ("other", "declared"),
            ]),
            &SchemaRegistry::new(),
        );
        for name in ["old", "middle", "nothing"] {
            let Err(RowDeletionProtection::Declared(protection)) = permit(
                &judgement,
                &id(name, None),
                None,
                PersistedDirectives::default(),
            ) else {
                panic!("an unrelated declared group must not exempt {name}");
            };
            assert!(matches!(
                (bound, &protection.reason),
                (None, DeclaredProtectionReason::PossibleLoopChild { .. })
                    | (
                        Some(_),
                        DeclaredProtectionReason::FormerlyUnboundLoopChild { .. }
                    )
            ));
        }
        assert!(
            permit(
                &judgement,
                &id("other", None),
                None,
                PersistedDirectives::default()
            )
            .is_ok()
        );
    }
}

#[test]
fn an_unprotected_declared_move_destination_still_represents_the_source() {
    let judgement = protections(
        &[resource("new", None, Some(false))],
        &[template(None, None, None, Some(true))],
        &moves(&[("old", "new")]),
        &SchemaRegistry::new(),
    );
    for name in ["old", "new"] {
        assert!(judgement.for_row(&id(name, None), None).is_none());
        assert!(
            permit(
                &judgement,
                &id(name, None),
                None,
                PersistedDirectives::default()
            )
            .is_ok()
        );
    }
}

#[test]
fn deletion_permit_uses_the_orphans_recorded_binding_and_directives() {
    let judgement = judge_configuration(&[], &[template(Some("cs"), None, None, Some(true))]);
    let schemas = SchemaRegistry::new();
    for (recorded_binding, recorded, expected) in [
        (Some(binding("old")), PersistedDirectives::default(), None),
        (
            None,
            PersistedDirectives::default(),
            Some(PreventDestroySource::ExplicitDirective),
        ),
        (
            Some(binding("old")),
            PersistedDirectives::default().with_prevent_destroy(true),
            Some(PreventDestroySource::ExplicitDirective),
        ),
    ] {
        let state = crate::resource::State::<NoPlaceholder>::existing(
            id("old", Some("east")).into_inner(),
            [],
        )
        .with_identifier("old-id");
        let orphan = Orphan::from_state(state, recorded_binding, recorded);
        let result = judgement.deletion_permit(&orphan, &schemas);
        match expected {
            Some(source) => assert_eq!(result.unwrap_err().source(), source),
            None => assert_eq!(result.unwrap().as_resolved(), &id("old", Some("east"))),
        }
    }
}

#[test]
fn ambiguous_destroy_remedies_name_each_unprotected_unbound_loop_in_scope() {
    for bound in [None, Some("m.cs")] {
        for setting in [None, Some(false)] {
            let judgement = judge_configuration(
                &[],
                &[
                    template_at(bound, Some("m"), None, Some(true), "protected.crn", 7),
                    template_at(None, Some("m"), None, setting, "other.crn", 19),
                    template_at(None, Some("m"), None, setting, "third.crn", 23),
                    template_at(None, Some("n"), None, setting, "outside.crn", 31),
                    template_at(Some("m.zs"), Some("m"), None, setting, "bound.crn", 41),
                    template_at(None, Some("m"), None, Some(true), "protected-too.crn", 53),
                ],
            );
            let protection = judgement.for_row(&id("m.old", None), None).unwrap();
            let destroy = protection.message(ProtectionContext::Destroy, Path::new("."));
            for location in ["other.crn:19", "third.crn:23"] {
                assert!(
                    destroy.contains(&format!("if the for at {location} created it instead, put `let` on that for and apply")),
                    "{destroy}",
                );
            }
            for location in ["outside.crn:31", "bound.crn:41", "protected-too.crn:53"] {
                assert!(!destroy.contains(location), "{destroy}");
            }
            let plan = protection.message(ProtectionContext::Plan, Path::new("."));
            assert!(!plan.contains("created it instead"), "{plan}");
            let json = serde_json::to_value(&protection).unwrap();
            let decoded: DeclaredProtection = serde_json::from_value(json).unwrap();
            assert_eq!(decoded, protection);
            assert_eq!(
                decoded.message(ProtectionContext::Destroy, Path::new(".")),
                destroy
            );
        }
    }
}

#[test]
fn two_unbound_loops_do_not_cancel_protection_or_create_claims() {
    for settings in [
        [Some(false), Some(true)],
        [Some(true), Some(false)],
        [Some(true), Some(true)],
    ] {
        let judgement = judge_configuration(
            &[],
            &[
                template(None, None, None, settings[0]),
                template(None, None, None, settings[1]),
            ],
        );
        assert!(matches!(
            judgement.for_row(&id("old", None), None).unwrap().reason,
            DeclaredProtectionReason::PossibleLoopChild { .. }
        ));
        assert_eq!(judgement.claimed_addresses().count(), 0);
    }
}

#[test]
fn explicit_false_and_absent_protection_do_not_protect_rows() {
    for setting in [None, Some(false)] {
        let judgement = judge_configuration(
            &[resource("a", Some("east"), setting)],
            &[
                template(None, None, None, setting),
                template(Some("cs"), None, None, setting),
            ],
        );
        for name in ["a", "cs[0]", "old"] {
            assert!(judgement.for_row(&id(name, None), None).is_none());
            assert!(
                permit(
                    &judgement,
                    &id(name, None),
                    None,
                    PersistedDirectives::default()
                )
                .is_ok()
            );
        }
    }
}

#[test]
fn schema_defaults_and_explicit_opt_out_apply_to_resources_and_templates() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        crate::schema::ResourceSchema::new("test.resource")
            .default_prevent_destroy()
            .validate()
            .unwrap(),
    );
    for setting in [None, Some(false)] {
        let judgement = protections(
            &[resource("a", Some("east"), setting)],
            &[template(None, None, Some("east"), setting)],
            &moves(&[]),
            &schemas,
        );
        for name in ["a", "old"] {
            let protection = judgement.for_row(&id(name, None), None);
            assert_eq!(
                protection.as_ref().map(|protection| protection.source),
                setting
                    .is_none()
                    .then_some(PreventDestroySource::SchemaDefault)
            );
            if let Some(protection) = protection {
                let text = protection.message(ProtectionContext::Destroy, Path::new("."));
                assert!(text.contains("set prevent_destroy = false"), "{text}");
                assert!(!text.contains("remove prevent_destroy"), "{text}");
            }
        }
    }
}

#[test]
fn bound_template_defaults_protect_direct_and_formerly_unbound_children() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        crate::schema::ResourceSchema::new("test.resource")
            .default_prevent_destroy()
            .validate()
            .unwrap(),
    );
    for setting in [None, Some(false)] {
        let judgement = protections(
            &[],
            &[template(Some("cs"), None, Some("east"), setting)],
            &moves(&[]),
            &schemas,
        );
        for (name, recorded_binding) in [("cs[0]", Some(binding("cs[0]"))), ("old", None)] {
            let result = judgement.deletion_permit(
                &orphan(
                    &id(name, None),
                    recorded_binding.as_ref(),
                    &PersistedDirectives::default().with_prevent_destroy(false),
                ),
                &schemas,
            );
            assert_eq!(
                result.err().map(|protection| protection.source()),
                setting
                    .is_none()
                    .then_some(PreventDestroySource::SchemaDefault)
            );
        }
    }
}

#[test]
fn a_known_list_shrink_has_no_retained_template_to_protect_the_removed_element() {
    let judgement = judge_configuration(&[resource("cs[0]", None, Some(true))], &[]);
    let row = id("cs[1]", None);
    assert!(judgement.for_row(&row, Some(&binding("cs[1]"))).is_none());
    assert!(
        permit(
            &judgement,
            &row,
            Some(&binding("cs[1]")),
            PersistedDirectives::default()
        )
        .is_ok()
    );
    assert!(
        permit(
            &judgement,
            &row,
            Some(&binding("cs[1]")),
            PersistedDirectives::default().with_prevent_destroy(true)
        )
        .is_err(),
        "shrinking a known list must still honor protection recorded in state"
    );
}

#[test]
fn loop_settings_and_recorded_settings_have_distinct_protection_semantics() {
    for (bound, name, recorded_binding) in [
        (true, "cs[0]", Some(binding("cs[0]"))),
        (false, "old", None),
        (false, "old[0]", Some(binding("old[0]"))),
        (true, "old", None),
    ] {
        for setting in [UNKNOWN_SETTING, "true", "false"] {
            let judgement = judge_configuration(&[], &[template_with_setting(bound, setting)]);
            assert_eq!(judgement.claimed_addresses().count(), 0);
            for recorded in [None, Some(true), Some(false)] {
                let directives = recorded.map_or_else(PersistedDirectives::default, |value| {
                    PersistedDirectives::default().with_prevent_destroy(value)
                });
                let result = permit(
                    &judgement,
                    &id(name, None),
                    recorded_binding.as_ref(),
                    directives,
                );
                let context = format!(
                    "bound={bound}, row={name}, binding={recorded_binding:?}, setting={setting}, recorded={recorded:?}"
                );
                if recorded == Some(true) {
                    assert_eq!(
                        result.unwrap_err(),
                        RowDeletionProtection::Existing(PreventDestroySource::ExplicitDirective),
                        "{context}",
                    );
                } else if setting == "true" || (setting == UNKNOWN_SETTING && recorded.is_none()) {
                    let Err(RowDeletionProtection::Declared(protection)) = result else {
                        panic!("{context}: expected loop protection");
                    };
                    assert_eq!(protection.setting_is_unknown(), setting == UNKNOWN_SETTING);
                    assert_eq!(
                        RowDeletionProtection::Declared(protection).resolved_source(),
                        (setting == "true").then_some(PreventDestroySource::ExplicitDirective),
                        "{context}",
                    );
                } else {
                    assert!(result.is_ok(), "{context}: {result:?}");
                }
            }
        }
    }
}

#[test]
fn recorded_false_for_an_unknown_setting_does_not_cancel_another_protecting_loop() {
    for (bound, known_binding, name, recorded_binding) in [
        (false, None, "old", None),
        (true, Some("other"), "old", None),
        (false, Some("cs"), "cs[0]", Some(binding("cs[0]"))),
    ] {
        let unknown = template_with_setting(bound, UNKNOWN_SETTING);
        let known = template(known_binding, None, None, Some(true));
        for templates in [
            [unknown.clone(), known.clone()],
            [known.clone(), unknown.clone()],
        ] {
            let judgement = judge_configuration(&[], &templates);
            let Err(RowDeletionProtection::Declared(protection)) = permit(
                &judgement,
                &id(name, None),
                recorded_binding.as_ref(),
                PersistedDirectives::default().with_prevent_destroy(false),
            ) else {
                panic!("the other loop must still protect the row, bound={bound}");
            };
            assert!(!protection.setting_is_unknown());
        }
    }
}

#[test]
fn recorded_false_for_an_unknown_setting_does_not_cancel_a_protecting_declaration() {
    for bound in [false, true] {
        let name = if bound { "cs[0]" } else { "old" };
        let recorded_binding = bound.then(|| binding(name));
        let unknown = template_with_setting(bound, UNKNOWN_SETTING);
        for (resources, moves) in [
            (vec![resource(name, None, Some(true))], moves(&[])),
            (vec![resource(name, Some("east"), Some(true))], moves(&[])),
            (
                vec![resource("new", None, Some(true))],
                moves(&[(name, "new")]),
            ),
        ] {
            let judgement = protections(
                &resources,
                std::slice::from_ref(&unknown),
                &moves,
                &SchemaRegistry::new(),
            );
            let protection = permit(
                &judgement,
                &id(name, None),
                recorded_binding.as_ref(),
                PersistedDirectives::default().with_prevent_destroy(false),
            )
            .unwrap_err();
            assert_eq!(
                protection.resolved_source(),
                Some(PreventDestroySource::ExplicitDirective),
                "bound={bound}, protection={protection:?}",
            );
        }
    }
}

#[test]
fn unknown_per_element_messages_list_context_specific_ways_out() {
    for (bound, name, recorded_binding) in [
        (true, "cs[0]", Some(binding("cs[0]"))),
        (false, "old", None),
        (true, "old", None),
    ] {
        let judgement = judge_configuration(&[], &[template_with_setting(bound, UNKNOWN_SETTING)]);
        let Err(RowDeletionProtection::Declared(protection)) = permit(
            &judgement,
            &id(name, None),
            recorded_binding.as_ref(),
            PersistedDirectives::default(),
        ) else {
            panic!("an unspecified recorded setting must stop for an unknown value");
        };
        for context in [ProtectionContext::Destroy, ProtectionContext::Plan] {
            let text = protection.message(context, Path::new("."));
            assert!(
                text.contains("the list and the value of prevent_destroy in its body are not known until apply"),
                "{text}",
            );
            assert!(
                text.contains("write `prevent_destroy = false` directly in the for body"),
                "{text}",
            );
            assert!(!text.contains("remove prevent_destroy"), "{text}");
            assert!(!text.contains("put `let`"), "{text}");
            match context {
                ProtectionContext::Destroy => {
                    assert!(text.contains("run `carina apply` first"), "{text}");
                    assert!(text.contains("or use --force"), "{text}");
                }
                ProtectionContext::Plan => {
                    assert!(
                        text.contains(
                            "undo the change that makes the list unknown and apply first"
                        ),
                        "{text}",
                    );
                    assert!(!text.contains("run `carina apply` first"), "{text}");
                    assert!(!text.contains("--force"), "{text}");
                }
            }
        }
    }
}

#[test]
fn move_connected_message_only_requires_opting_out_on_the_declaration() {
    let judgement = protections(
        &[resource("new", None, Some(true))],
        &[],
        &moves(&[("old", "new")]),
        &SchemaRegistry::new(),
    );
    let protection = judgement.for_row(&id("old", Some("east")), None).unwrap();
    for context in [ProtectionContext::Destroy, ProtectionContext::Plan] {
        let text = protection.message(context, Path::new("."));
        assert_eq!(
            text,
            "Cannot delete mock.test.resource.old (provider instance `east`): a `moved` block connects it to mock.test.resource.new (provider instance `default`), which has prevent_destroy. To delete it on purpose: remove prevent_destroy on that declaration."
        );
    }
}

#[test]
fn schema_default_messages_describe_the_default_and_restore_it_by_removing_the_opt_out() {
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        crate::schema::ResourceSchema::new("test.resource")
            .default_prevent_destroy()
            .validate()
            .unwrap(),
    );
    let judgement = protections(
        &[resource("a", Some("east"), None)],
        &[],
        &moves(&[]),
        &schemas,
    );
    for recorded in [false, true] {
        let directives = if recorded {
            PersistedDirectives::default()
        } else {
            PersistedDirectives::default().with_prevent_destroy(false)
        };
        let Err(RowDeletionProtection::Declared(protection)) =
            judgement.deletion_permit(&orphan(&id("a", None), None, &directives), &schemas)
        else {
            panic!("other-instance protection must retain its declaration diagnostic");
        };
        for context in [ProtectionContext::Destroy, ProtectionContext::Plan] {
            let text = protection.message(context, Path::new("."));
            assert!(
                text.contains("resource type is protected from destruction by default"),
                "{text}"
            );
            assert!(
                text.contains("set prevent_destroy = false and apply"),
                "{text}"
            );
            assert!(
                text.ends_with("then remove `prevent_destroy = false` again."),
                "{text}"
            );
            assert_eq!(
                text.contains("change the provider instance back"),
                recorded,
                "{text}"
            );
            assert!(!text.contains("has prevent_destroy"), "{text}");
            assert!(!text.contains("add prevent_destroy again"), "{text}");
        }
    }
    let judgement = protections(
        &[resource("new", None, None)],
        &[
            template(Some("cs"), None, None, None),
            template(None, None, None, None),
        ],
        &moves(&[("old", "new")]),
        &schemas,
    );
    for name in ["old", "cs[0]", "anonymous"] {
        let protection = judgement.for_row(&id(name, None), None).unwrap();
        for context in [ProtectionContext::Destroy, ProtectionContext::Plan] {
            let text = protection.message(context, Path::new("."));
            assert!(
                text.contains("resource type is protected from destruction by default"),
                "{text}"
            );
            assert!(!text.contains("has prevent_destroy"), "{text}");
            assert!(!text.contains("prevent_destroy in its body"), "{text}");
        }
    }
}

#[test]
fn messages_name_the_row_declaration_and_context_specific_ways_out() {
    let row = id("a", None);
    let judgement = judge_configuration(&[resource("a", Some("east"), Some(true))], &[]);
    for recorded in [false, true] {
        let Err(RowDeletionProtection::Declared(protection)) = permit(
            &judgement,
            &row,
            None,
            PersistedDirectives::default().with_prevent_destroy(recorded),
        ) else {
            panic!("expected declared protection");
        };
        let text = protection.message(ProtectionContext::Plan, Path::new("."));
        assert!(
            text.contains(&row.to_string())
                && text.contains("`east`")
                && text.contains("`default`"),
            "{text}"
        );
        assert_eq!(
            text.contains("change the provider instance back"),
            recorded,
            "{text}"
        );
        assert!(!text.contains("--force"));
    }
    for bound in [None, Some("cs")] {
        let judgement = judge_configuration(&[], &[template(bound, None, None, Some(true))]);
        let protection = judgement.for_row(&id("old", None), None).unwrap();
        let destroy = protection.message(ProtectionContext::Destroy, Path::new("."));
        let plan = protection.message(ProtectionContext::Plan, Path::new("."));
        assert!(
            destroy.contains("main.crn:7") && destroy.contains("prevent_destroy"),
            "{destroy}"
        );
        assert!(destroy.contains("run `carina apply` first"), "{destroy}");
        assert_eq!(
            destroy.matches("a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply").count(),
            1,
            "{destroy}"
        );
        let destroy = protection.message(ProtectionContext::Destroy, Path::new("../infra/project"));
        assert!(
            destroy.contains("run `carina apply ../infra/project` first"),
            "{destroy}"
        );
        assert_eq!(destroy.contains("put `let`"), bound.is_none());
        assert!(
            plan.contains("to keep the resource, undo the change that makes the list unknown; to allow the deletion, remove prevent_destroy in the for body"),
            "{plan}"
        );
        assert!(
            !plan.contains("run `carina apply` first")
                && !plan.contains("put `let`")
                && !plan.contains("--force"),
            "{plan}"
        );
    }
}

#[test]
fn loop_remedies_restore_changed_instances_before_advising_apply() {
    for (bound, name, known_destroy_remedy, changed_destroy_remedy) in [
        (
            Some("cs"),
            "cs[0]",
            "remove prevent_destroy in the for body",
            "remove prevent_destroy in the for body",
        ),
        (
            None,
            "old",
            "run `carina apply` first: a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply; put `let` on the `for` and apply, with the same effect; or remove prevent_destroy in the for body",
            "if the `for` itself changed its provider instance, change it back to `{instance}`; then run `carina apply`: a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply; or put `let` on the `for` and apply, with the same effect; or remove prevent_destroy in the for body",
        ),
        (
            Some("cs"),
            "old",
            "run `carina apply` first: a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply; or remove prevent_destroy in the for body",
            "if the `for` itself changed its provider instance, change it back to `{instance}`; then run `carina apply`: a resource the for created is then recorded as protected and stays; one that nothing declares any more is deleted by that apply; or remove prevent_destroy in the for body",
        ),
    ] {
        for unknown_setting in [false, true] {
            for (row_instance, loop_instance) in [
                (None, None),
                (Some("east"), Some("east")),
                (None, Some("east")),
                (Some("east"), None),
                (Some("east"), Some("west")),
            ] {
                let judgement =
                    judge_configuration(&[], &[template(bound, None, loop_instance, Some(true))]);
                let mut protection = judgement.for_row(&id(name, row_instance), None).unwrap();
                let declaration = match &mut protection.reason {
                    DeclaredProtectionReason::LoopChild { declaration }
                    | DeclaredProtectionReason::PossibleLoopChild { declaration }
                    | DeclaredProtectionReason::FormerlyUnboundLoopChild { declaration } => {
                        declaration
                    }
                    _ => panic!("expected loop protection"),
                };
                declaration.unknown_setting = unknown_setting;
                for context in [ProtectionContext::Destroy, ProtectionContext::Plan] {
                    let expected_remedy = match (
                        context,
                        unknown_setting,
                        row_instance != loop_instance,
                    ) {
                        (ProtectionContext::Destroy, true, false) => {
                            "run `carina apply` first; write `prevent_destroy = false` directly in the for body; or use --force"
                        }
                        (ProtectionContext::Destroy, true, true) => {
                            "if the `for` itself changed its provider instance, change it back to `{instance}`; then run `carina apply`; write `prevent_destroy = false` directly in the for body; or use --force"
                        }
                        (ProtectionContext::Destroy, false, false) => known_destroy_remedy,
                        (ProtectionContext::Destroy, false, true) => changed_destroy_remedy,
                        (ProtectionContext::Plan, true, false) => {
                            "undo the change that makes the list unknown and apply first, or write `prevent_destroy = false` directly in the for body"
                        }
                        (ProtectionContext::Plan, true, true) => {
                            "undo the change that makes the list unknown and, if the `for` itself changed its provider instance, change it back to `{instance}`; then apply, or write `prevent_destroy = false` directly in the for body"
                        }
                        (ProtectionContext::Plan, false, false) => {
                            "to keep the resource, undo the change that makes the list unknown; to allow the deletion, remove prevent_destroy in the for body"
                        }
                        (ProtectionContext::Plan, false, true) => {
                            "to keep the resource, undo the change that makes the list unknown and, if the `for` itself changed its provider instance, change it back to `{instance}`; to allow the deletion, remove prevent_destroy in the for body"
                        }
                    };
                    let text = protection.message(context, Path::new("."));
                    let (_, remedy) = text.split_once(". To continue: ").unwrap();
                    assert_eq!(
                        remedy,
                        format!(
                            "{}.",
                            expected_remedy.replace("{instance}", instance(row_instance))
                        ),
                        "{text}",
                    );
                    if matches!(context, ProtectionContext::Plan) {
                        assert!(!text.contains("--force"), "{text}");
                    }
                }
            }
        }
    }
}

#[test]
fn successful_plans_keep_their_saved_format_without_diagnostics() {
    let saved = serde_json::to_value(crate::plan::Plan::new()).unwrap();
    assert!(saved.get("errors").is_none());
    // The force override is explicit and retains the exact persisted instance.
    let row = id("a", Some("east"));
    assert_eq!(DeclaredProtections::force_delete(&row).as_resolved(), &row);
}

#[test]
fn plans_with_declared_protection_errors_serialize_and_round_trip() {
    use crate::plan::{Plan, PlanError, PlanErrorKind, UnresolvedSavedPlan};

    let judgement = protections(
        &[
            resource("a", Some("east"), Some(true)),
            resource("new", None, Some(true)),
        ],
        &[],
        &moves(&[("old", "new")]),
        &SchemaRegistry::new(),
    );
    let mut errors = Vec::new();
    for name in ["a", "old"] {
        let protection = judgement.for_row(&id(name, None), None).unwrap();
        errors.push(PlanError::new(
            id(name, None).into_inner(),
            PlanErrorKind::DeclaredPreventDestroy(Box::new(protection)),
        ));
    }
    for (bound, name) in [(None, "old"), (Some("cs"), "cs[0]"), (Some("cs"), "old")] {
        let judgement = judge_configuration(&[], &[template(bound, None, None, Some(true))]);
        let protection = judgement.for_row(&id(name, None), None).unwrap();
        errors.push(PlanError::new(
            id(name, None).into_inner(),
            PlanErrorKind::DeclaredPreventDestroy(Box::new(protection)),
        ));
    }
    let judgement = protections(
        &[],
        &[template_with_setting(true, UNKNOWN_SETTING)],
        &moves(&[("old", "cs[0]")]),
        &SchemaRegistry::new(),
    );
    errors.push(PlanError::new(
        id("old", None).into_inner(),
        PlanErrorKind::DeclaredPreventDestroy(Box::new(
            judgement
                .for_row(&id("old", None), Some(&binding("old")))
                .unwrap(),
        )),
    ));
    let judgement = judge_configuration(
        &[],
        &[template(Some("o.i.cs"), Some("o.i"), None, Some(true))],
    );
    let row = id("o.mock_test_resource_12345678", None);
    errors.push(PlanError::new(
        row.clone().into_inner(),
        PlanErrorKind::DeclaredPreventDestroy(Box::new(judgement.for_row(&row, None).unwrap())),
    ));
    let mut plan = Plan::new();
    for error in &errors {
        plan.add_error(error.clone());
    }
    let json = serde_json::to_value(&plan).unwrap();
    let decoded: Vec<PlanError> = serde_json::from_value(json["errors"].clone()).unwrap();
    assert_eq!(decoded, errors);
    for (original, decoded) in errors.iter().zip(&decoded) {
        assert_eq!(
            original
                .display_with_project_dir(Path::new("."))
                .to_string(),
            decoded.display_with_project_dir(Path::new(".")).to_string()
        );
    }
    assert_eq!(serde_json::to_value(plan.clone()).unwrap(), json);
    let saved: UnresolvedSavedPlan = serde_json::from_value(json.clone()).unwrap();
    assert!(saved.has_errors());
    assert_eq!(serde_json::to_value(saved).unwrap(), json);
}
