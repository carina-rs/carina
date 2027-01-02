use super::*;
use crate::effect::{DeferredReplaceDelete, DeferredReplacePayload, NonEmptyDeletes};
use crate::plan::{SavedPlan, UnresolvedSavedPlan};

fn id(identity: &'static str, instance: Option<&str>) -> ResolvedResourceId {
    ResolvedResourceId::with_provider_identity(
        "mock",
        "test.resource",
        identity,
        instance.map(str::to_string),
    )
}

fn row(
    id: ResolvedResourceId,
    kind: PlanningCurrentKind,
    identifier: Option<&str>,
) -> PlanningStateRow {
    PlanningStateRow::from_persisted(
        id,
        identifier.map(|value| AppliedIdentifier::new(value).unwrap()),
        kind,
        None,
        Default::default(),
        Default::default(),
        Vec::new(),
    )
}

fn old_row(identifier: &str, instance: Option<&str>) -> PlanningStateRow {
    let mut row = row(id("a", None), PlanningCurrentKind::None, None);
    row.deposed.push(PlanningDeposedRow::from_persisted(
        DeposedKey::new_unique(),
        identifier.to_string(),
        instance.map(str::to_string),
        Default::default(),
        Default::default(),
    ));
    row
}

fn rows(rows: impl IntoIterator<Item = PlanningStateRow>) -> PlanningStateRows {
    rows.into_iter().collect()
}

fn saved(plan: Plan) -> UnresolvedSavedPlan {
    SavedPlan::from(crate::test_support::snapshot_plan(&plan)).into()
}

fn current_delete(id: ResolvedResourceId) -> DeferredReplaceDelete {
    DeferredReplaceDelete {
        id,
        identifier: AppliedIdentifier::new("object").unwrap(),
        generation: EffectGeneration::Current,
        directives: Default::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
        previous_attributes: Default::default(),
    }
}

fn deferred_template() -> crate::effect::DeferredCreatePayload {
    deferred_template_with_instance(None)
}

fn deferred_template_with_instance(instance: Option<&str>) -> crate::effect::DeferredCreatePayload {
    use crate::parser::{DeferredForExpression, DeferredForTarget, ForBinding};
    use crate::resource::{LoopSlot, ModuleSource, Value, absolute_binding_address_for_test};
    type LoopResource = crate::resource::Resource<ModuleSource, LoopSlot>;
    crate::test_support::compiled_loop(Box::new(DeferredForExpression::new(
        None,
        1,
        "for item in upstream.items".to_string(),
        DeferredForTarget::bound(absolute_binding_address_for_test("items")).unwrap(),
        Value::root_resource_ref("upstream", "items", vec![]),
        ForBinding::Simple("item".to_string()),
        LoopResource::with_provider(
            "mock",
            "test.resource",
            "items",
            instance.map(str::to_owned),
        ),
    )))
}

#[test]
fn shared_object_is_forgotten_across_rows() {
    let old = old_row("object", Some("west"));
    let key = old.deposed[0].key.clone();
    let owner = row(
        id("n", Some("west")),
        PlanningCurrentKind::Applied,
        Some("object"),
    );
    let rows = rows([old, owner]);
    let work = classify_deposed_generations(&rows, &[]);
    assert!(work.deletes.is_empty());
    assert!(work.errors.is_empty());
    assert_eq!(work.forgotten, [(id("a", Some("west")), key)]);

    let mut plan = Plan::new();
    add_deposed_rows(&mut plan, &rows, &[]);
    assert!(plan.effects().is_empty());
    assert_eq!(plan.abandoned_deposed_generations().count(), 1);
    assert!(plan.has_mutations());
}

#[test]
fn provider_type_and_instance_are_all_part_of_object_identity() {
    for (provider, resource_type, instance) in [
        ("other", "test.resource", Some("west")),
        ("mock", "test.other", Some("west")),
        ("mock", "test.resource", Some("east")),
        ("mock", "test.resource", None),
    ] {
        let owner_id = ResolvedResourceId::with_provider_identity(
            provider,
            resource_type,
            "n",
            instance.map(str::to_string),
        );
        let work = classify_deposed_generations(
            &rows([
                old_row("object", Some("west")),
                row(owner_id, PlanningCurrentKind::Applied, Some("object")),
            ]),
            &[],
        );
        assert_eq!(work.deletes.len(), 1);
        assert!(work.forgotten.is_empty());
        assert!(work.errors.is_empty());
    }
}

#[test]
fn only_persisted_applied_current_objects_are_owners() {
    for kind in [
        PlanningCurrentKind::None,
        PlanningCurrentKind::MissingIdentifier,
        PlanningCurrentKind::CreateInFlight,
        PlanningCurrentKind::CreateOutcomeUnknown,
    ] {
        let work = classify_deposed_generations(
            &rows([
                old_row("object", None),
                row(id("n", None), kind, Some("object")),
            ]),
            &[],
        );
        assert_eq!(work.deletes.len(), 1);
        assert!(work.forgotten.is_empty());
        assert!(work.errors.is_empty());
    }
}

#[test]
fn refresh_cannot_replace_the_persisted_current_object_for_comparison() {
    let owner_id = id("n", None);
    let persisted = rows([
        old_row("object", None),
        row(
            owner_id.clone(),
            PlanningCurrentKind::Applied,
            Some("object"),
        ),
    ]);
    for current in [
        Current::absent(owner_id.as_inner().clone()),
        Current::from_snapshot(
            crate::resource::SnapshotState::existing(owner_id.as_inner().clone(), [])
                .with_identifier("canonical-object"),
        ),
    ] {
        let refreshed = persisted
            .clone()
            .with_current_observations(&HashMap::from([(owner_id.as_inner().clone(), current)]));
        let work = classify_deposed_generations(&refreshed, &[]);
        assert!(work.deletes.is_empty());
        assert_eq!(work.forgotten.len(), 1);
    }
}

#[test]
fn empty_generation_identifier_keeps_its_error() {
    let old = old_row("", None);
    let key = old.deposed[0].key.clone();
    let work = classify_deposed_generations(&rows([old]), &[]);
    assert!(work.deletes.is_empty());
    assert!(work.forgotten.is_empty());
    assert!(matches!(&work.errors[..], [PlanError {
        kind: crate::plan::PlanErrorKind::MissingDeposedProviderIdentifier { key: actual, .. }, ..
    }] if actual == &key));
}

#[test]
fn destroy_forgets_shared_generations_even_when_the_owner_is_not_a_delete_target() {
    let owner_id = id("n", None);
    let rows = rows([
        old_row("object", None),
        row(
            owner_id.clone(),
            PlanningCurrentKind::Applied,
            Some("object"),
        ),
    ]);
    let graph = crate::resolved_graph::resolve_expanded_graph(
        crate::parser::ExpandedInferredFile::default().into(),
    )
    .unwrap();
    let schemas = SchemaRegistry::new();
    let configuration = StateRowConfiguration::resolve(
        &graph,
        &crate::effect::ResolvedMovePairs::from_addressed_moves(
            crate::effect::AddressedMoves::preserve_addresses(&[]),
        ),
        &crate::identifier::OtherInstanceMatches::empty(),
        &rows.iter().map(StateRowAddress::from_row).collect(),
        &schemas,
    )
    .unwrap();
    let current = HashMap::from([(
        owner_id.as_inner().clone(),
        Current::from_snapshot(
            crate::resource::SnapshotState::existing(owner_id.as_inner().clone(), [])
                .with_identifier("object"),
        ),
    )]);
    for delete_owner in [false, true] {
        let targets = delete_owner
            .then(|| crate::row_protection::DeclaredProtections::force_delete(&owner_id))
            .into_iter()
            .collect();
        let plan =
            DestroyPlan::from_state(targets, &current, &rows, &configuration, &schemas).unwrap();
        assert!(plan.plan().has_mutations());
        assert_eq!(plan.plan().abandoned_deposed_generations().count(), 1);
        assert_eq!(plan.plan().effects().len(), usize::from(delete_owner));
        assert!(plan.plan().effects().iter().all(|effect| matches!(effect,
            Effect::Delete { id, generation: EffectGeneration::Current, .. } if id == &owner_id)));
    }
}

#[test]
fn saved_deposed_delete_requires_the_recorded_key_identifier_and_instance() {
    let old = old_row("object", Some("west"));
    let original = rows([old]);
    let mut plan = Plan::new();
    add_deposed_rows(&mut plan, &original, &[]);
    let plan = saved(plan);
    validate_saved_plan_objects(&plan, &original).unwrap();
    for change in 0..4 {
        let mut changed = original.clone();
        match change {
            0 => changed.0[0].deposed.clear(),
            1 => changed.0[0].deposed[0].key = DeposedKey::new_unique(),
            2 => changed.0[0].deposed[0].identifier = "different-object".to_string(),
            3 => changed.0[0].deposed[0].provider_instance = Some("east".to_string()),
            _ => unreachable!(),
        }
        assert!(matches!(
            validate_saved_plan_objects(&plan, &changed),
            Err(SavedPlanObjectChange::DeposedDeleteChanged { .. })
        ));
    }
    assert!(matches!(
        validate_saved_plan_objects(&plan, &PlanningStateRows::default()),
        Err(SavedPlanObjectChange::DeposedDeleteChanged { .. })
    ));
    let mut shared = original;
    shared.0.push(row(
        id("n", Some("west")),
        PlanningCurrentKind::Applied,
        Some("object"),
    ));
    assert!(matches!(
        validate_saved_plan_objects(&plan, &shared),
        Err(SavedPlanObjectChange::DeleteOwned { .. })
    ));
}

#[test]
fn saved_forget_requires_the_generation_and_a_remaining_current_owner() {
    let original = rows([
        old_row("object", None),
        row(id("n", None), PlanningCurrentKind::Applied, Some("object")),
    ]);
    let mut plan = Plan::new();
    add_deposed_rows(&mut plan, &original, &[]);
    let plan = saved(plan);
    validate_saved_plan_objects(&plan, &original).unwrap();
    let mut missing = original.clone();
    missing.0[0].deposed.clear();
    assert!(matches!(
        validate_saved_plan_objects(&plan, &missing),
        Err(SavedPlanObjectChange::ForgottenGenerationChanged { .. })
    ));
    missing = original.clone();
    missing.0[0].deposed[0].provider_instance = Some("other".to_string());
    assert!(matches!(
        validate_saved_plan_objects(&plan, &missing),
        Err(SavedPlanObjectChange::ForgottenGenerationChanged { .. })
    ));
    missing = original;
    missing.0.pop();
    assert!(matches!(
        validate_saved_plan_objects(&plan, &missing),
        Err(SavedPlanObjectChange::ForgottenOwnerGone { .. })
    ));
    assert!(matches!(
        validate_saved_plan_objects(&plan, &PlanningStateRows::default()),
        Err(SavedPlanObjectChange::ForgottenGenerationChanged { .. })
    ));
}

#[test]
fn saved_malformed_generation_can_still_be_abandoned_under_remove() {
    let old = old_row("", Some("old-route"));
    let mut plan = Plan::new();
    plan.add(Effect::Remove { id: old.id.clone() });
    plan.abandon_deposed_generation(id("a", Some("old-route")), old.deposed[0].key.clone());
    validate_saved_plan_objects(&saved(plan), &rows([old])).unwrap();
}

#[test]
fn saved_ownerless_forget_requires_remove_of_the_same_row() {
    let old = old_row("old-object", None);
    let mut plan = Plan::new();
    plan.abandon_deposed_generation(old.id.clone(), old.deposed[0].key.clone());
    let rows = rows([old]);
    assert!(matches!(
        validate_saved_plan_objects(&saved(plan.clone()), &rows),
        Err(SavedPlanObjectChange::ForgottenOwnerGone { .. })
    ));
    plan.add(Effect::Remove {
        id: id("other", None),
    });
    assert!(matches!(
        validate_saved_plan_objects(&saved(plan.clone()), &rows),
        Err(SavedPlanObjectChange::ForgottenOwnerGone { .. })
    ));
    plan.add(Effect::Remove { id: id("a", None) });
    validate_saved_plan_objects(&saved(plan), &rows).unwrap();
}

#[test]
fn saved_current_delete_rejects_a_different_applied_object_in_its_row() {
    for shape in [
        DeleteShape::Orphan,
        DeleteShape::Replacement(false),
        DeleteShape::Replacement(true),
        DeleteShape::DeferredReplacement(false),
    ] {
        let plan = saved(deleting_plan(shape));
        let mut changed = row(
            id("a", None),
            PlanningCurrentKind::Applied,
            Some("replacement-object"),
        );
        // A partly applied create-before-destroy plan retains the planned
        // object as an old generation alongside its new current object.
        changed.deposed = old_row("object", None).deposed;
        let error = validate_saved_plan_objects(&plan, &rows([changed]))
            .expect_err("a saved current delete must reject a replacement in its own row");
        let text = error.to_string();
        for expected in [
            "mock.test.resource.a",
            "identifier 'object'",
            "identifier 'replacement-object'",
        ] {
            assert!(text.contains(expected), "{shape:?}: {text}");
        }
    }
}

#[test]
fn saved_current_delete_rejects_a_different_object_in_its_moved_source() {
    for absorbed_move in [false, true] {
        for absorbed_delete in [false, true] {
            let edge = MoveEdge::for_test(id("a", None), id("moved", None), None);
            let mut plan = Plan::new();
            if absorbed_move {
                let mut template = deferred_template();
                template
                    .takeovers
                    .push(crate::effect::DeferredChildOp::Move(edge));
                plan.add(Effect::DeferredCreate(template));
            } else {
                plan.add(Effect::Move(edge));
            }
            let delete = current_delete(id("moved", None));
            if absorbed_delete {
                let template = deferred_template();
                plan.add(Effect::DeferredReplace(Box::new(
                    DeferredReplacePayload::new(
                        NonEmptyDeletes::try_new(vec![delete]).unwrap(),
                        template.template.clone(),
                        template.dependency_template.clone(),
                    ),
                )));
            } else {
                plan.add_delete(delete);
            }
            let plan = saved(plan);
            for source_route in [None, Some("new-route")] {
                let error = validate_saved_plan_objects(
                    &plan,
                    &rows([row(
                        id("a", source_route),
                        PlanningCurrentKind::Applied,
                        Some("replacement-object"),
                    )]),
                )
                .expect_err("a saved current delete must check the row its move consumes");
                let text = error.to_string();
                for expected in [
                    "mock.test.resource.a",
                    "identifier 'object'",
                    "identifier 'replacement-object'",
                ] {
                    assert!(
                        text.contains(expected),
                        "absorbed_move={absorbed_move}, absorbed_delete={absorbed_delete}, source_route={source_route:?}: {text}"
                    );
                }
            }
        }
    }
}

#[test]
fn saved_current_delete_checks_both_existing_move_rows() {
    let mut plan = Plan::new();
    plan.add(Effect::Move(MoveEdge::for_test(
        id("a", None),
        id("moved", None),
        None,
    )));
    plan.add_delete(current_delete(id("moved", None)));
    let plan = saved(plan);
    for reverse in [false, true] {
        let mut recorded = vec![
            row(id("a", None), PlanningCurrentKind::Applied, Some("object")),
            row(
                id("moved", None),
                PlanningCurrentKind::Applied,
                Some("replacement-object"),
            ),
        ];
        if reverse {
            recorded.reverse();
        }
        let error = validate_saved_plan_objects(&plan, &rows(recorded)).unwrap_err();
        assert!(
            matches!(error, SavedPlanObjectChange::CurrentDeleteChanged { id: changed, .. }
            if *changed == id("moved", None))
        );
    }
}

#[test]
fn saved_current_delete_rejects_rows_without_an_applied_current_object() {
    for shape in [
        DeleteShape::Orphan,
        DeleteShape::Replacement(false),
        DeleteShape::Replacement(true),
        DeleteShape::DeferredReplacement(false),
    ] {
        let plan = saved(deleting_plan(shape));
        for (kind, recorded_identifier) in [
            PlanningCurrentKind::None,
            PlanningCurrentKind::MissingIdentifier,
            PlanningCurrentKind::CreateInFlight,
            PlanningCurrentKind::CreateOutcomeUnknown,
        ]
        .into_iter()
        .flat_map(|kind| {
            [None, Some("object"), Some("replacement-object")].map(|identifier| (kind, identifier))
        })
        .chain([(PlanningCurrentKind::Applied, None)])
        {
            assert!(
                matches!(
                    validate_saved_plan_objects(
                        &plan,
                        &rows([row(id("a", None), kind, recorded_identifier)]),
                    ),
                    Err(SavedPlanObjectChange::CurrentDeleteUnrecorded {
                        id: missing,
                        identifier,
                    }) if *missing == id("a", None) && identifier.as_str() == "object"
                ),
                "{shape:?}, {kind:?}, {recorded_identifier:?}"
            );
        }
    }
}

#[test]
fn saved_current_delete_rejects_its_deposed_object_while_create_is_in_flight() {
    for shape in [
        DeleteShape::Orphan,
        DeleteShape::Replacement(false),
        DeleteShape::Replacement(true),
        DeleteShape::DeferredReplacement(false),
    ] {
        let plan = saved(deleting_plan(shape));
        let mut creating = row(id("a", None), PlanningCurrentKind::CreateInFlight, None);
        creating.deposed = old_row("object", None).deposed;
        let error = validate_saved_plan_objects(&plan, &rows([creating]))
            .expect_err("an old generation does not authorize a saved current delete");
        assert!(
            matches!(error, SavedPlanObjectChange::CurrentDeleteUnrecorded { .. }),
            "{shape:?}: {error}"
        );
        assert_eq!(
            error.to_string(),
            "State no longer records identifier 'object' as the current object of mock.test.resource.a",
            "{shape:?}"
        );
    }
}

#[test]
fn saved_current_delete_checks_persisted_identity_before_refresh_observations() {
    let mut plan = Plan::new();
    plan.add_delete(current_delete(id("a", None)));
    let mut changed = row(
        id("a", None),
        PlanningCurrentKind::Applied,
        Some("replacement-object"),
    );
    // An observation of the planned object must not mask the authoritative row.
    changed.identifier = Some(AppliedIdentifier::new("object").unwrap());
    let error = validate_saved_plan_objects(&saved(plan), &rows([changed])).unwrap_err();
    assert!(matches!(
        error,
        SavedPlanObjectChange::CurrentDeleteChanged { .. }
    ));
}

#[test]
fn saved_object_change_diagnostics_escape_and_bound_provider_identifiers() {
    let raw = "id'\\\n\t\u{1b}\u{7}";
    for value in [raw.to_string(), format!("{raw}{}", "x".repeat(20 * 1024))] {
        let identifier = AppliedIdentifier::new(value.clone()).unwrap();
        let key = DeposedKey::new_unique();
        let errors = [
            SavedPlanObjectChange::CurrentDeleteChanged {
                id: Box::new(id("a", None)),
                planned_identifier: identifier.clone(),
                recorded_identifier: AppliedIdentifier::new("recorded").unwrap(),
            },
            SavedPlanObjectChange::CurrentDeleteChanged {
                id: Box::new(id("a", None)),
                planned_identifier: AppliedIdentifier::new("planned").unwrap(),
                recorded_identifier: identifier.clone(),
            },
            SavedPlanObjectChange::CurrentDeleteUnrecorded {
                id: Box::new(id("a", None)),
                identifier: identifier.clone(),
            },
            SavedPlanObjectChange::DeposedDeleteChanged {
                id: Box::new(id("a", None)),
                key: key.clone(),
                identifier: identifier.clone(),
            },
            SavedPlanObjectChange::DeleteOwned {
                id: Box::new(id("a", None)),
                identifier: identifier.clone(),
                owner: Box::new(id("n", None)),
            },
            SavedPlanObjectChange::ForgottenOwnerGone {
                id: Box::new(id("a", None)),
                key,
                identifier: identifier.clone(),
            },
        ];
        for error in errors {
            let text = error.to_string();
            assert!(text.contains("'id\\'\\\\\\n\\t\\u{1b}\\u{7}"), "{text}");
            assert!(!text.contains(['\n', '\t', '\u{1b}', '\u{7}']), "{text:?}");
            assert!(!text.contains(raw), "{text:?}");
            if value.len() > crate::provider_text::MAX_PROVIDER_TEXT_BYTES {
                assert!(text.contains("truncated"), "{text}");
                assert!(text.len() < crate::provider_text::MAX_PROVIDER_TEXT_BYTES + 512);
            }
        }
        assert_eq!(
            identifier.as_str(),
            value,
            "diagnostics must preserve raw identity"
        );
    }
}

#[test]
fn forgotten_generation_change_reports_only_its_row_and_key() {
    let key = DeposedKey::new_unique();
    let error = SavedPlanObjectChange::ForgottenGenerationChanged {
        id: Box::new(id("a", None)),
        key: key.clone(),
    };
    assert_eq!(
        error.to_string(),
        format!(
            "The forgotten deposed generation `{key}` of mock.test.resource.a is no longer recorded as planned"
        )
    );
}

#[test]
fn saved_current_delete_checks_ownership_and_rejects_an_unrecorded_object() {
    let mut plan = Plan::new();
    plan.add_delete(current_delete(id("a", None)));
    let plan = saved(plan);
    let owner = row(id("n", None), PlanningCurrentKind::Applied, Some("object"));
    assert!(matches!(
        validate_saved_plan_objects(&plan, &rows([owner.clone()])),
        Err(SavedPlanObjectChange::DeleteOwned { .. })
    ));
    assert!(matches!(
        validate_saved_plan_objects(&plan, &PlanningStateRows::default()),
        Err(SavedPlanObjectChange::CurrentDeleteUnrecorded { .. })
    ));
    validate_saved_plan_objects(
        &plan,
        &rows([
            row(id("a", None), PlanningCurrentKind::Applied, Some("object")),
            owner.clone(),
        ]),
    )
    .unwrap();
    assert!(matches!(
        validate_saved_plan_objects(
            &plan,
            &rows([
                row(
                    id("a", None),
                    PlanningCurrentKind::Applied,
                    Some("different-object")
                ),
                owner,
            ])
        ),
        Err(SavedPlanObjectChange::CurrentDeleteChanged { .. })
    ));
    assert!(matches!(
        validate_saved_plan_objects(
            &plan,
            &rows([row(
                id("n", Some("other")),
                PlanningCurrentKind::Applied,
                Some("object"),
            )]),
        ),
        Err(SavedPlanObjectChange::CurrentDeleteUnrecorded { .. })
    ));
}

#[test]
fn saved_replacement_delete_accepts_its_moved_source_as_own_row() {
    for absorbed in [false, true] {
        let edge = MoveEdge::for_test(id("a", None), id("moved", None), None);
        let mut plan = Plan::new();
        if absorbed {
            let mut template = deferred_template();
            template
                .takeovers
                .push(crate::effect::DeferredChildOp::Move(edge));
            plan.add(Effect::DeferredCreate(template));
        } else {
            plan.add(Effect::Move(edge));
        }
        plan.add_delete(current_delete(id("moved", None)));
        plan.add(Effect::Create(crate::resource::ResolvedResource::from_id(
            id("moved", None),
        )));
        validate_saved_plan_objects(
            &saved(plan),
            &rows([row(
                id("a", None),
                PlanningCurrentKind::Applied,
                Some("object"),
            )]),
        )
        .unwrap();
    }
}

#[test]
fn saved_deferred_replacement_checks_absorbed_current_and_deposed_deletes() {
    for deposed in [false, true] {
        let old = old_row("object", None);
        let mut delete = current_delete(id("a", None));
        if deposed {
            delete.generation = EffectGeneration::Deposed(old.deposed[0].key.clone());
        }
        let template = deferred_template();
        let mut plan = Plan::new();
        plan.add(Effect::DeferredReplace(Box::new(
            DeferredReplacePayload::new(
                NonEmptyDeletes::try_new(vec![delete]).unwrap(),
                template.template.clone(),
                template.dependency_template.clone(),
            ),
        )));
        let plan = saved(plan);
        let mut state = rows([old]);
        let result = validate_saved_plan_objects(&plan, &state);
        if deposed {
            result.unwrap();
        } else {
            assert!(matches!(
                result,
                Err(SavedPlanObjectChange::CurrentDeleteUnrecorded { .. })
            ));
            validate_saved_plan_objects(
                &plan,
                &rows([row(
                    id("a", None),
                    PlanningCurrentKind::Applied,
                    Some("object"),
                )]),
            )
            .unwrap();
        }
        state.0.push(row(
            id("n", None),
            PlanningCurrentKind::Applied,
            Some("object"),
        ));
        assert!(matches!(
            validate_saved_plan_objects(&plan, &state),
            Err(SavedPlanObjectChange::DeleteOwned { .. })
        ));
    }
}

fn string(value: &str) -> crate::resource::Value {
    crate::resource::Value::Concrete(crate::resource::ConcreteValue::String(value.into()))
}

#[derive(Debug, Clone, Copy)]
enum DeleteShape {
    Orphan,
    OldGeneration,
    Replacement(bool),
    DeferredReplacement(bool),
}

impl DeleteShape {
    fn reason(self) -> crate::plan::ImportDeleteReason {
        use crate::plan::ImportDeleteReason;
        match self {
            Self::OldGeneration | Self::DeferredReplacement(true) => {
                ImportDeleteReason::OldGeneration
            }
            Self::Orphan => ImportDeleteReason::NoLongerInConfiguration,
            Self::Replacement(_) | Self::DeferredReplacement(false) => ImportDeleteReason::Replaced,
        }
    }
}

const DELETE_SHAPES: [DeleteShape; 6] = [
    DeleteShape::Orphan,
    DeleteShape::OldGeneration,
    DeleteShape::Replacement(false),
    DeleteShape::Replacement(true),
    DeleteShape::DeferredReplacement(false),
    DeleteShape::DeferredReplacement(true),
];

fn deleting_plan(shape: DeleteShape) -> Plan {
    let mut delete = current_delete(id("a", None));
    if matches!(
        shape,
        DeleteShape::OldGeneration | DeleteShape::DeferredReplacement(true)
    ) {
        delete.generation = EffectGeneration::Deposed(DeposedKey::new_unique());
    }
    let mut plan = Plan::new();
    match shape {
        DeleteShape::Orphan | DeleteShape::OldGeneration => plan.add_delete(delete),
        DeleteShape::Replacement(create_first) => {
            let resource = crate::resource::ResolvedResource::from_id(id("a", None));
            let mut target = resource.as_resource().clone();
            target.directives.create_before_destroy = create_first;
            let mut schemas = SchemaRegistry::new();
            schemas.insert(
                "mock",
                crate::schema::PatternResourceSchema::new("test.resource")
                    .with_coexisting_replacement()
                    .validate()
                    .unwrap(),
            );
            let replacement = crate::replacement::resolve_replacement(
                crate::replacement::ReplacementRequest::new(
                    resource.replace_inner(target),
                    NonEmptyDeletes::try_new(vec![delete]).unwrap(),
                ),
                &schemas,
            )
            .unwrap();
            plan.add_replacement(crate::plan::ReplacementGroup {
                replacement,
                changed_create_only: crate::effect::ChangedCreateOnly::new(vec![
                    "name".to_string(),
                ])
                .unwrap(),
                cascade_ref_hints: Vec::new(),
                consumer_updates: Default::default(),
            });
        }
        DeleteShape::DeferredReplacement(_) => {
            let template = deferred_template();
            plan.add(Effect::DeferredReplace(Box::new(
                DeferredReplacePayload::new(
                    NonEmptyDeletes::try_new(vec![delete]).unwrap(),
                    template.template.clone(),
                    template.dependency_template.clone(),
                ),
            )));
        }
    }
    plan
}

fn add_import(
    plan: &mut Plan,
    target: ResolvedResourceId,
    identifier: crate::resource::Value,
    deferred: bool,
) {
    if deferred {
        let operation = crate::effect::DeferredChildOp::Import {
            id: target,
            identifier,
        };
        if let Some(Effect::DeferredReplace(payload)) = plan
            .effects_mut()
            .iter_mut()
            .find(|effect| matches!(effect, Effect::DeferredReplace(_)))
        {
            payload.takeovers.push(operation);
        } else {
            let mut template = deferred_template();
            template.takeovers.push(operation);
            plan.add(Effect::DeferredCreate(template));
        }
    } else {
        plan.add(Effect::Import {
            id: target,
            identifier,
        });
    }
}

#[test]
fn import_comparison_covers_every_delete_shape_and_both_import_carriers() {
    use crate::plan::PlanErrorKind;
    use crate::resource::SecretDiagnosticError;
    for shape in DELETE_SHAPES {
        for deferred in [false, true] {
            let target = id(if deferred { "items[0]" } else { "n" }, None);
            let mut plan = deleting_plan(shape);
            add_import(&mut plan, target.clone(), string("object"), deferred);
            assert_eq!(plan.import_identifiers().count(), 1);
            validate_plan_import_objects(&mut plan);
            let [error] = plan.errors() else {
                panic!("{shape:?}: {:?}", plan.errors())
            };
            assert_eq!(error.resource_id, *target.as_inner());
            assert!(
                matches!(&error.kind, PlanErrorKind::ImportObjectDeleted {
                identifier: SecretDiagnosticError::Public(identifier), owner, reason,
            } if identifier.as_str() == "object" && **owner == id("a", None) && *reason == shape.reason()),
                "{shape:?}: {error:?}"
            );
            assert!(
                serde_json::to_value(&error.kind).is_err(),
                "conflict errors must never be saved"
            );
        }
    }
}

#[test]
fn provider_instance_change_is_a_replacement_without_display_metadata() {
    for moved in [false, true] {
        let mut plan = Plan::new();
        let owner = id(if moved { "moved" } else { "a" }, None);
        if moved {
            plan.add(Effect::Move(MoveEdge::for_test(
                id("a", None),
                owner.clone(),
                None,
            )));
        }
        plan.add_delete(current_delete(owner.clone()));
        plan.add(Effect::Create(crate::resource::ResolvedResource::from_id(
            id(if moved { "moved" } else { "a" }, Some("other")),
        )));
        add_import(&mut plan, id("n", None), string("object"), false);
        assert_eq!(plan.replace_display_info().count(), 0);
        let saved = saved(plan.clone());
        assert_eq!(saved.replacement_intents().count(), 0);
        validate_plan_import_objects(&mut plan);
        let [error] = plan.errors() else {
            panic!("missing replacement conflict: {:?}", plan.errors())
        };
        assert!(
            matches!(&error.kind, crate::plan::PlanErrorKind::ImportObjectDeleted {
                owner: actual, reason: crate::plan::ImportDeleteReason::Replaced, ..
            } if **actual == owner),
            "{error:?}"
        );
        assert_eq!(
            import_objects::saved_import_delete_errors(&saved).as_slice(),
            plan.errors()
        );
    }
}

#[test]
fn import_comparison_is_independent_of_target_address_including_the_same_row() {
    for target in ["a", "n", "k.r", "rs[0]", "mock_test_resource_16fd5378"] {
        let mut plan = deleting_plan(DeleteShape::OldGeneration);
        add_import(&mut plan, id(target, None), string("object"), false);
        validate_plan_import_objects(&mut plan);
        let [error] = plan.errors() else {
            panic!("missing conflict for {target}")
        };
        assert_eq!(error.resource_id, *id(target, None).as_inner());
    }
}

#[test]
fn saved_import_delete_pairs_are_rejected_without_replanning_or_provider_calls() {
    for shape in DELETE_SHAPES {
        for deferred in [false, true] {
            let target = id(if deferred { "items[0]" } else { "n" }, None);
            // Construct the pre-fix plan value directly; no historical binary
            // is needed and the live-plan guard must not sanitize this fixture.
            let mut plan = deleting_plan(shape);
            add_import(&mut plan, target.clone(), string("object"), deferred);
            let saved = saved(plan);
            let errors = import_objects::saved_import_delete_errors(&saved);
            assert_eq!(errors.len(), 1, "{shape:?}, deferred={deferred}");
            assert!(
                matches!(&errors[0].kind, crate::plan::PlanErrorKind::ImportObjectDeleted { reason, .. }
                if *reason == shape.reason())
            );
            // This must also work if the holding row has changed or vanished:
            // the conflicting pair is present in the saved effects themselves.
            assert!(
                matches!(validate_saved_plan_objects(&saved, &PlanningStateRows::default()),
                Err(SavedPlanObjectChange::ImportObjectDeleted { target: rejected, owner })
                if *rejected == *target.as_inner() && *owner == id("a", None)),
                "{shape:?}, deferred={deferred}"
            );
        }
    }
}

#[test]
fn import_comparison_distinguishes_provider_type_instance_and_identifier() {
    for (provider, resource_type, instance, identifier) in [
        ("other", "test.resource", None, "object"),
        ("mock", "test.other", None, "object"),
        ("mock", "test.resource", Some("east"), "object"),
        ("mock", "test.resource", None, "other-object"),
    ] {
        for deferred in [false, true] {
            let mut plan = deleting_plan(DeleteShape::Orphan);
            let target = ResolvedResourceId::with_provider_identity(
                provider,
                resource_type,
                "n",
                instance.map(str::to_string),
            );
            add_import(&mut plan, target, string(identifier), deferred);
            validate_plan_import_objects(&mut plan);
            assert!(plan.errors().is_empty());
            validate_saved_plan_objects(
                &saved(plan),
                &rows([row(
                    id("a", None),
                    PlanningCurrentKind::Applied,
                    Some("object"),
                )]),
            )
            .unwrap();
        }
    }
}

#[test]
fn unknown_imports_and_objects_without_a_delete_keep_the_existing_policy() {
    for deferred in [false, true] {
        let mut unknown = deleting_plan(DeleteShape::Orphan);
        add_import(
            &mut unknown,
            id("n", None),
            crate::resource::Value::root_resource_ref("producer", "identifier", vec![]),
            deferred,
        );
        validate_plan_import_objects(&mut unknown);
        assert!(unknown.errors().is_empty());
        validate_saved_plan_objects(
            &saved(unknown),
            &rows([row(
                id("a", None),
                PlanningCurrentKind::Applied,
                Some("object"),
            )]),
        )
        .unwrap();

        for remove in [false, true] {
            let mut plan = Plan::new();
            if remove {
                plan.add(Effect::Remove { id: id("a", None) });
            }
            add_import(&mut plan, id("n", None), string("object"), deferred);
            validate_plan_import_objects(&mut plan);
            assert!(plan.errors().is_empty());
            validate_saved_plan_objects(
                &saved(plan),
                &rows([row(
                    id("a", None),
                    PlanningCurrentKind::Applied,
                    Some("object"),
                )]),
            )
            .unwrap();
        }
    }
}

#[test]
fn secret_and_derived_import_identifiers_match_without_diagnostic_plaintext() {
    use crate::resource::{
        ConcreteValue, DeferredValue, SecretDiagnosticError, SecretPayload, Value, ValueString,
    };
    let marker = "PRIVATE_IMPORT_IDENTIFIER";
    for value in [
        Value::Deferred(DeferredValue::Secret(SecretPayload::from_observation(
            string(marker),
        ))),
        Value::Concrete(ConcreteValue::String(ValueString::diagnostic_sensitive(
            marker,
        ))),
    ] {
        let mut plan = Plan::new();
        let mut delete = current_delete(id("a", None));
        delete.identifier = AppliedIdentifier::new(marker).unwrap();
        plan.add_delete(delete);
        add_import(&mut plan, id("n", None), value, false);
        // Keep available secret material for this direct saved-plan fixture.
        // Redacted saved identifiers have no known provider identifier to compare.
        let snapshot: SavedPlan = plan.to_snapshot().into();
        let saved = UnresolvedSavedPlan::from(snapshot);
        let error = validate_saved_plan_objects(&saved, &PlanningStateRows::default()).unwrap_err();
        assert!(matches!(
            error,
            SavedPlanObjectChange::ImportObjectDeleted { .. }
        ));
        assert!(!error.to_string().contains(marker));
        validate_plan_import_objects(&mut plan);
        let [error] = plan.errors() else {
            panic!("secret conflict was missed")
        };
        assert!(matches!(
            error.kind,
            crate::plan::PlanErrorKind::ImportObjectDeleted {
                identifier: SecretDiagnosticError::InsideSecret,
                ..
            }
        ));
        let text = error
            .display_with_project_dir(std::path::Path::new("."))
            .to_string();
        assert!(text.contains("import id (sensitive)"), "{text}");
        assert!(!text.contains(marker), "{text}");
        assert!(!format!("{error:?}").contains(marker));
    }
}

#[test]
fn import_error_escapes_the_identifier_and_state_block_addresses() {
    let mut plan = Plan::new();
    let owner = id("a\"\\", None);
    let target = id("n\"\\", None);
    let identifier = "id'\\\n\t\u{1b}";
    let mut delete = current_delete(owner.clone());
    delete.identifier = AppliedIdentifier::new(identifier).unwrap();
    plan.add_delete(delete);
    add_import(&mut plan, target.clone(), string(identifier), false);
    validate_plan_import_objects(&mut plan);
    let [error] = plan.errors() else {
        panic!("escaped identifier must still match")
    };
    let text = error
        .display_with_project_dir(std::path::Path::new("."))
        .to_string();
    assert!(
        text.contains("import id 'id\\'\\\\\\n\\t\\u{1b}'"),
        "{text}"
    );
    let from = crate::plan::state_block_address(owner.as_inner());
    let to = crate::plan::state_block_address(target.as_inner());
    assert!(
        text.contains(&format!("moved {{ from = {from} to = {to} }}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("removed {{ from = {from} }}")),
        "{text}"
    );
    assert!(
        !text.contains(identifier),
        "raw control characters reached the diagnostic"
    );
}

#[test]
fn import_comparison_uses_the_old_generations_provider_instance() {
    for instance in [None, Some("west"), Some("east")] {
        let old = old_row("object", Some("west"));
        let mut plan = Plan::new();
        add_deposed_rows(&mut plan, &rows([old.clone()]), &[]);
        add_import(&mut plan, id("n", instance), string("object"), false);
        let saved = saved(plan.clone());
        validate_plan_import_objects(&mut plan);
        if instance == Some("west") {
            let [error] = plan.errors() else {
                panic!("matching old route must be rejected")
            };
            assert!(
                matches!(&error.kind, crate::plan::PlanErrorKind::ImportObjectDeleted { owner, .. }
                if owner.provider_instance() == Some("west"))
            );
            assert!(matches!(
                validate_saved_plan_objects(&saved, &rows([old])),
                Err(SavedPlanObjectChange::ImportObjectDeleted { .. })
            ));
        } else {
            assert!(plan.errors().is_empty());
            validate_saved_plan_objects(&saved, &rows([old])).unwrap();
        }
    }
}

#[test]
fn every_executed_import_is_compared_even_after_unrelated_imports() {
    let mut plan = deleting_plan(DeleteShape::OldGeneration);
    add_import(&mut plan, id("safe", None), string("another-object"), false);
    add_import(&mut plan, id("n", None), string("object"), false);
    add_import(&mut plan, id("items[0]", None), string("object"), true);
    let saved = saved(plan.clone());
    validate_plan_import_objects(&mut plan);
    let targets: Vec<_> = plan
        .errors()
        .iter()
        .map(|error| error.resource_id.clone())
        .collect();
    assert_eq!(
        targets,
        [
            id("n", None).into_inner(),
            id("items[0]", None).into_inner()
        ]
    );
    let errors = import_objects::saved_import_delete_errors(&saved);
    assert_eq!(errors.as_slice(), plan.errors());
}

#[test]
fn saved_move_source_collision_uses_the_live_plan_judgement_and_message() {
    use crate::effect::MoveEdge;
    use crate::resource::ResolvedResource;

    for (source_instance, desired_instance) in [
        (None, None),
        (Some("east"), Some("east")),
        (Some("east"), None),
        (None, Some("east")),
    ] {
        let edge = MoveEdge::for_test(id("a", source_instance), id("m", source_instance), None);
        let mut plan = Plan::new();
        plan.add(Effect::Move(edge.clone()));
        plan.add(Effect::Create(ResolvedResource::from_id(id(
            "a",
            desired_instance,
        ))));
        let wire = saved(plan);
        let expected = validate_move_source_collisions([edge.authority()], |_| true, |_| false)
            .unwrap_err()
            .to_string();
        assert!(expected.contains("First apply the moved block"));
        let original = rows([row(
            id("a", source_instance),
            PlanningCurrentKind::Applied,
            Some("object"),
        )]);
        let error = validate_saved_plan_objects(&wire, &original).unwrap_err();
        assert!(matches!(
            error,
            SavedPlanObjectChange::MoveSourceCollision(_)
        ));
        assert_eq!(error.to_string(), expected);
        validate_saved_plan_objects(&wire, &PlanningStateRows::default()).unwrap();
    }
}

#[test]
fn saved_move_source_collision_omits_migration_advice_for_swaps_and_shifts() {
    use crate::effect::MoveEdge;
    use crate::resource::ResolvedResource;

    for (pairs, desired, collision) in [
        ([("a", "b"), ("b", "a")], ["a", "b"], "a"),
        ([("a", "b"), ("b", "c")], ["b", "c"], "b"),
    ] {
        let mut plan = Plan::new();
        for (from, to) in pairs {
            plan.add(Effect::Move(MoveEdge::for_test(
                id(from, None),
                id(to, None),
                None,
            )));
        }
        for address in desired {
            plan.add(Effect::Create(ResolvedResource::from_id(id(address, None))));
        }
        let original = rows(
            pairs.map(|(from, _)| row(id(from, None), PlanningCurrentKind::Applied, Some(from))),
        );
        let error = validate_saved_plan_objects(&saved(plan), &original).unwrap_err();
        assert!(matches!(
            error,
            SavedPlanObjectChange::MoveSourceCollision(_)
        ));
        assert_eq!(
            error.to_string(),
            format!(
                "moved/rename pair from mock.test.resource {collision} collides with a desired resource: applying this plan would both upsert and clean up the same resource id"
            )
        );
    }
}

#[test]
fn saved_move_source_deferred_collision_requires_the_same_provider_instance() {
    use crate::effect::MoveEdge;

    for (source_instance, desired_instance) in [
        (None, None),
        (Some("east"), Some("east")),
        (Some("east"), None),
        (None, Some("east")),
        (Some("east"), Some("west")),
    ] {
        for replace in [false, true] {
            let edge = MoveEdge::for_test(
                id("items[0]", source_instance),
                id("m", source_instance),
                None,
            );
            let mut plan = Plan::new();
            plan.add(Effect::Move(edge));
            let template = deferred_template_with_instance(desired_instance);
            if replace {
                plan.add(Effect::DeferredReplace(Box::new(
                    DeferredReplacePayload::new(
                        NonEmptyDeletes::try_new(vec![current_delete(id("other", None))]).unwrap(),
                        template.template,
                        template.dependency_template,
                    ),
                )));
            } else {
                plan.add(Effect::DeferredCreate(template));
            }
            let wire = saved(plan);
            let original = rows([
                row(
                    id("items[0]", source_instance),
                    PlanningCurrentKind::Applied,
                    Some("source-object"),
                ),
                row(
                    id("other", None),
                    PlanningCurrentKind::Applied,
                    Some("object"),
                ),
            ]);
            let result = validate_saved_plan_objects(&wire, &original);
            if source_instance == desired_instance {
                let error = result.unwrap_err();
                assert!(matches!(
                    error,
                    SavedPlanObjectChange::MoveSourceCollision(_)
                ));
                assert_eq!(
                    error.to_string(),
                    "moved/rename pair from mock.test.resource items[0] collides with a desired resource: applying this plan would both upsert and clean up the same resource id"
                );
            } else {
                result
                    .expect("a deferred template under another instance does not claim the source");
            }
        }
    }
}
