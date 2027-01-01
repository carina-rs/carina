//! Previously: a display plan's public getter exposed raw observation history.
use super::*;
use crate::classified_plan::PlanAction;

#[test]
fn outside_removal_uses_protected_history_instead_of_raw_comparison_values() {
    use crate::explicit::{ExplicitFieldsView, build_from_value};
    use crate::resource::{ExpandedResource, ExpandedValue, ResolvedResource, SnapshotState};
    use crate::schema::{
        PatternAttributeSchema, PatternAttributeType as AT, PatternResourceSchema,
    };

    let text = |value: &str| ExpandedValue::Concrete(ConcreteValue::String(value.into()));
    let tags = |entries: Vec<(&str, ExpandedValue)>| {
        ExpandedValue::Concrete(ConcreteValue::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        ))
    };
    let desired: ExpandedResource = ExpandedResource::with_provider("mock", "test.Item", "e", None)
        .with_attribute("tags", tags(vec![("a", text("2"))]));
    let record = ExplicitFieldsView::from_desired(build_from_value(&tags(vec![(
        "tags",
        tags(vec![("a", text("1"))]),
    )])));
    let observed = SnapshotState::existing(
        desired.id.clone(),
        BTreeMap::from([(
            "tags".into(),
            tags(vec![("a", text("1")), ("outside", text("PRIVATE_HISTORY"))]).to_snapshot(),
        )]),
    );
    let authority = IndexMap::from([(
        "tags".into(),
        tags(vec![("outside", text("PRIVATE_HISTORY").into_secret())]),
    )]);
    let observation = crate::value::ProtectedObservation::from_authority(
        &observed,
        Some(&crate::value::SecretProtection::attributes(&authority)),
        None,
    );
    let id = desired.id.clone();
    let mut plan: Plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("e"),
        from: Box::new(observed),
        to: ResolvedResource::new(desired.with_dependency_phase(())),
        changed_attributes: vec!["tags".into()],
    });
    let mut history = HistoricalDisplayAttributes::for_test_plan(&plan);
    history.set_update_from_observation(&observation);
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        PatternResourceSchema::new("test.Item")
            .attribute(PatternAttributeSchema::optional("tags", AT::map(AT::string())).build())
            .validate()
            .unwrap(),
    );
    let (schemas, provider) =
        crate::provider::comparison_fixture_for_test(&schemas, std::iter::once(&id));
    let rows = build_detail_rows_by_instance(
        &plan.effects()[0],
        Some(&schemas),
        DetailLevel::Full,
        &history,
        Some(&HashMap::from([(id, record)])),
        &provider,
        DetailComparisons::Planning(&crate::references::prepare_empty_for_tests()),
    )
    .unwrap();
    let DetailRow::MapDiff { entries, .. } = &rows[0] else {
        panic!("{rows:?}")
    };
    let removed = entries
        .iter()
        .find(
            |entry| matches!(entry, MapDiffEntryIR::Removed { key, .. } if key.raw() == "outside"),
        )
        .unwrap();
    let MapDiffEntryIR::Removed {
        value, annotation, ..
    } = removed
    else {
        unreachable!()
    };
    assert_eq!(value.plain(), "(secret)");
    assert_eq!(annotation.as_deref(), Some("# not managed by Carina"));
}

fn classified_update_rows_match_execution_plan(prepared: bool) {
    use crate::classified_plan::ClassifiedPlan;
    use crate::resource::{ExpandedResource, ExpandedValue, ResolvedResource, SnapshotState};

    let entry = |key: &str| {
        ExpandedValue::Concrete(ConcreteValue::Map(IndexMap::from([(
            "key".into(),
            ExpandedValue::Concrete(ConcreteValue::String(key.into())),
        )])))
    };
    let kept = entry("kept");
    let released = entry("released");
    let desired: ExpandedResource = ExpandedResource::new("test.Item", "item")
        .with_attribute(
            "payload",
            ExpandedValue::Concrete(ConcreteValue::String("unchanged-private".into())),
        )
        .with_attribute(
            "name",
            ExpandedValue::Concrete(ConcreteValue::String("new".into())),
        )
        .with_attribute(
            "rules",
            ExpandedValue::Concrete(ConcreteValue::List(vec![kept.clone()])),
        );
    let observed = SnapshotState::existing(
        desired.id.clone(),
        BTreeMap::from([
            (
                "payload".into(),
                Value::Concrete(ConcreteValue::String("unchanged-private".into())),
            ),
            (
                "name".into(),
                Value::Concrete(ConcreteValue::String("old".into())),
            ),
            (
                "rules".into(),
                Value::Concrete(ConcreteValue::List(vec![
                    released.to_snapshot(),
                    kept.to_snapshot(),
                ])),
            ),
        ]),
    );
    let secret_authority = IndexMap::from([(
        "payload".into(),
        ExpandedValue::Concrete(ConcreteValue::String("unchanged-private".into())).into_secret(),
    )]);
    let observation = crate::value::ProtectedObservation::from_authority(
        &observed,
        Some(&crate::value::SecretProtection::attributes(
            &secret_authority,
        )),
        None,
    );
    let mut plan: Plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("item"),
        from: Box::new(observed),
        to: ResolvedResource::new(desired.with_dependency_phase(())),
        changed_attributes: vec!["name".into()],
    });
    plan.add(Effect::ReleaseListKeys {
        id: crate::resource::ResolvedResourceId::new(plan.effects()[0].resource_id().clone()),
        attribute: "rules".into(),
        key_field: crate::schema::FieldName::declared("key"),
        keys: crate::effect::ReleasedListKeys::try_new(vec![crate::effect::ReleasedListKey::new(
            "released",
            released.to_snapshot(),
        )])
        .unwrap(),
    });
    let plan = plan.admit(&SchemaRegistry::new()).unwrap();
    let mut historical = HistoricalDisplayAttributes::for_plan(&plan);
    historical.set_update_from_observation(&observation);
    let classified = ClassifiedPlan::new(
        &plan,
        &crate::data_source_value::ExecutableDataSourceValues::empty(),
        &historical,
    )
    .unwrap();
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        &SchemaRegistry::new(),
        std::iter::once(plan.effects()[0].resource_id()),
    );
    let references = crate::references::prepare_empty_for_tests();
    let comparisons = DetailComparisons::Planning(&references);
    let expected = build_detail_rows_by_instance(
        &plan.effects()[0],
        Some(&schemas),
        DetailLevel::Full,
        &historical,
        None,
        &provider,
        comparisons,
    )
    .unwrap();
    let prepared_display;
    let display = if prepared {
        prepared_display = PreparedPlanDisplay::build(
            std::sync::Arc::new(classified),
            historical.clone(),
            DetailLevel::Full,
            &schemas,
            &HashMap::new(),
            &provider,
            &references,
        )
        .unwrap();
        prepared_display.view(OtherChanges::Present)
    } else {
        PlanDisplay::unprepared(&classified, &historical, comparisons, OtherChanges::Present)
    };
    let PlanAction::Update { from, .. } = &display.plan().actions()[0] else {
        panic!("expected Update")
    };
    assert_eq!(
        render_value(&from.attributes["payload"]).plain(),
        "(secret)"
    );
    assert!(
        matches!(&from.attributes["rules"], Value::Concrete(ConcreteValue::List(entries)) if entries.len() == 1)
    );
    let actual = display
        .detail_rows(0, DetailLevel::Full, Some(&schemas), None, &provider)
        .unwrap();
    crate::assert_differ_eq!(actual.as_ref(), (expected).as_slice());
}

#[test]
fn classified_unprepared_update_detail_rows_use_execution_history() {
    classified_update_rows_match_execution_plan(false);
}

#[test]
fn classified_prepared_update_detail_rows_use_execution_history() {
    classified_update_rows_match_execution_plan(true);
}

// Fix 5 RED/PIN: the public display path must not expose divergent history.
#[test]
fn observed_secret_public_display_rejects_kind_divergence() {
    use crate::resource::{ExpandedResource, ExpandedValue, ResolvedResource, SnapshotState};
    let desired: ExpandedResource = ExpandedResource::new("test.Item", "item").with_attribute(
        "payload",
        ExpandedValue::Concrete(ConcreteValue::Map(IndexMap::from([(
            "original".into(),
            ExpandedValue::Concrete(ConcreteValue::String("authored".into())).into_secret(),
        )]))),
    );
    let observed = SnapshotState::existing(
        desired.id.clone(),
        HashMap::from([(
            "payload".into(),
            Value::Concrete(ConcreteValue::List(vec![Value::Concrete(
                ConcreteValue::String("x".into()),
            )])),
        )]),
    );
    let mut plan: Plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("item"),
        from: Box::new(observed),
        to: ResolvedResource::new(desired.with_dependency_phase(())),
        changed_attributes: vec!["payload".into()],
    });
    let plan = plan.admit(&SchemaRegistry::new()).unwrap();
    let historical = HistoricalDisplayAttributes::empty();
    let classified = crate::classified_plan::ClassifiedPlan::for_test_admitted(&plan);
    let display = PlanDisplay::unprepared(
        &classified,
        &historical,
        DetailComparisons::RecordedEffects,
        OtherChanges::Present,
    );
    let PlanAction::Update {
        from,
        identifier: _,
        to: _,
        changed_attributes: _,
    } = &display.plan().actions()[0]
    else {
        panic!("expected update")
    };
    assert!(
        from.attributes.is_empty(),
        "history requires an owner product"
    );
    assert!(
        from.attributes
            .get("payload")
            .is_none_or(|value| !render_value(value).plain().contains("'x'")),
        "public plan getter exposed divergent observed history: {from:?}"
    );
    let (schemas, provider) = crate::provider::comparison_fixture_for_test(
        &SchemaRegistry::new(),
        std::iter::once(&from.id),
    );
    let rows = display
        .detail_rows(0, DetailLevel::Full, Some(&schemas), None, &provider)
        .unwrap();
    assert!(
        !format!("{rows:?}").contains("'x'"),
        "public detail rows exposed divergent observed history: {rows:?}"
    );
    let observations = crate::value::ObservationState::empty_for_test()
        .protect(crate::value::ObservationInputs::Display {
            deleted: &std::collections::HashMap::new(),
            plan: &plan,
            current: &HashMap::new(),
        })
        .unwrap();
    let historical = HistoricalDisplayAttributes::from_observations(&plan, &observations).unwrap();
    let classified = crate::classified_plan::ClassifiedPlan::for_test_admitted(&plan);
    let display = PlanDisplay::unprepared(
        &classified,
        &historical,
        DetailComparisons::RecordedEffects,
        OtherChanges::Present,
    );
    let rows = display
        .detail_rows(0, DetailLevel::Full, Some(&schemas), None, &provider)
        .unwrap();
    assert!(!format!("{rows:?}").contains("'x'"));
    assert!(format!("{rows:?}").contains("(secret)"));
}

#[test]
fn observed_secret_display_rejects_a_batch_owned_by_another_plan() {
    let plan: Plan = Plan::new();
    let other: Plan = Plan::new();
    let observations = crate::value::ObservationState::empty_for_test()
        .protect(crate::value::ObservationInputs::Display {
            deleted: &std::collections::HashMap::new(),
            plan: &other,
            current: &HashMap::new(),
        })
        .unwrap();
    assert!(matches!(
        HistoricalDisplayAttributes::from_observations(&plan, &observations),
        Err(crate::value::SerializationError::ObservationPlanMismatch)
    ));
}

#[test]
fn observed_secret_display_plan_getter_protects_update_history() {
    use crate::resource::{ExpandedResource, ExpandedValue, ResolvedResource, SnapshotState};
    let desired: ExpandedResource = ExpandedResource::new("test.Item", "item").with_attribute(
        "payload",
        ExpandedValue::Concrete(ConcreteValue::String("authored".into())).into_secret(),
    );
    let observed = SnapshotState::existing(
        desired.id.clone(),
        HashMap::from([(
            "payload".into(),
            Value::Concrete(ConcreteValue::String("different-observed".into())),
        )]),
    );
    let mut plan: Plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::effect::fixture_applied_identifier("item"),
        from: Box::new(observed),
        to: ResolvedResource::new(desired.with_dependency_phase(())),
        changed_attributes: vec!["payload".into()],
    });
    let plan = plan.admit(&SchemaRegistry::new()).unwrap();
    let historical = HistoricalDisplayAttributes::for_test_plan(&plan);
    let classified = crate::classified_plan::ClassifiedPlan::for_test_admitted(&plan);
    let display = PlanDisplay::unprepared(
        &classified,
        &historical,
        DetailComparisons::RecordedEffects,
        OtherChanges::Present,
    );
    let PlanAction::Update {
        from,
        identifier: _,
        to: _,
        changed_attributes: _,
    } = &display.plan().actions()[0]
    else {
        panic!("expected update")
    };
    assert_eq!(
        render_value(&from.attributes["payload"]).plain(),
        "(secret)"
    );
}

// R4 RED: public delete refinement rejects another resource without a panic.
#[test]
fn observed_secret_delete_identity_mismatch_returns_error() {
    let plan: Plan = Plan::new();
    let mut display = HistoricalDisplayAttributes::for_test_plan(&plan);
    let key = DeletedInstanceKey::new(
        ResourceId::with_identity("test.Item", "item"),
        EffectGeneration::Current,
        "item-id",
    );
    let other = crate::resource::SnapshotState::existing(
        ResourceId::with_identity("test.Item", "other"),
        HashMap::new(),
    );
    let observation = crate::value::ProtectedObservation::classified(&other);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        display.set_delete_from_observation(key, &observation)
    }));
    assert!(result.is_ok(), "identity mismatch must be a typed error");
    assert!(format!("{:?}", result.unwrap()).contains("Err"));
}

// R7 PIN: replacement sub-rows keep the same change decisions as Update.
#[test]
fn observed_secret_nested_replace_rows_keep_changed_and_unchanged_marks() {
    let string = |text: &str| Value::Concrete(ConcreteValue::String(text.into()));
    let map = |entries: Vec<(&str, Value)>| {
        Value::Concrete(ConcreteValue::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        ))
    };
    let desired: crate::resource::Resource<
        crate::resource::ModuleSource,
        crate::resource::SnapshotLeaf,
    > = crate::resource::Resource::new("test.Item", "item")
        .with_attribute(
            "config",
            map(vec![
                (
                    "payload",
                    map(vec![("original", string("authored-private").into_secret())]),
                ),
                ("env", string("new-public")),
                ("stable", string("unchanged-nested")),
            ]),
        )
        .with_attribute("stable", string("unchanged-top-level"));
    let raw = HashMap::from([
        (
            "config".into(),
            map(vec![
                (
                    "payload",
                    Value::Concrete(ConcreteValue::List(vec![string("observed-private")])),
                ),
                ("env", string("old-public")),
                ("stable", string("unchanged-nested")),
            ]),
        ),
        ("stable".into(), string("unchanged-top-level")),
    ]);
    let historical = crate::value::ProtectedObservation::from_authority(
        &crate::resource::SnapshotState::existing(desired.id.clone(), raw.clone()),
        Some(&crate::value::SecretProtection::attributes(
            &desired.attributes,
        )),
        None,
    )
    .display_attributes()
    .clone();
    let current = CanonicalComparisonAttributes::from_unschematized(
        crate::resource::UnschematizedComparisonAttributes::new(raw),
    );
    let to = CanonicalComparisonAttributes::from_unschematized(
        crate::resource::UnschematizedComparisonAttributes::new(desired.resolved_attributes()),
    );
    let rows = crate::differ::PlanningComparison::with_references(
        &crate::references::prepare_empty_for_tests(),
        &desired.id,
        |comparison| {
            build_replace_rows_from_attributes(
                &historical,
                &current,
                None,
                &NestedWriteOnlyRecord::new(),
                &desired,
                &to,
                &["config".into()],
                &[],
                None,
                DetailLevel::Full,
                None,
                *comparison,
            )
        },
    )
    .unwrap();
    let [
        DetailRow::MapDiffForcesReplacement { key, entries },
        DetailRow::HiddenUnchanged { count: 1 },
    ] = rows.as_slice()
    else {
        panic!("replacement must retain changed rows and unchanged count: {rows:?}")
    };
    assert_eq!(key, "config");
    let [
        MapDiffEntryIR::Changed {
            key: env, old, new, ..
        },
        MapDiffEntryIR::Changed {
            key: payload,
            old: hidden_old,
            new: hidden_new,
            ..
        },
    ] = entries.as_slice()
    else {
        panic!("only divergent payload and public env change: {entries:?}")
    };
    assert_eq!(env, &RenderedKey::from_raw("env"));
    assert_eq!(old.plain(), "'old-public'");
    assert_eq!(new.plain(), "'new-public'");
    assert_eq!(payload, &RenderedKey::from_raw("payload"));
    assert_eq!(hidden_old.plain(), "(secret)");
    assert_eq!(hidden_new.plain(), "{original: (secret)}");
    assert!(!format!("{rows:?}").contains("observed-private"));
    assert!(!format!("{rows:?}").contains("authored-private"));
}
