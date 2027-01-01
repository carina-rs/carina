use super::*;
use carina_core::effect::Effect;
use carina_core::parser::{DeferredForExpression, ForBinding};
use carina_core::resource::{
    AbsoluteBindingAddress, ConcreteValue, Directives, NoPlaceholder, ResolvedResource, Resource,
    ResourceId, State, Value,
};
use carina_core::schema::{AttributeSchema, AttributeType, ResourceSchema, StructField};
use carina_core::value::format_value;

fn resolved(resource: Resource) -> ResolvedResource {
    ResolvedResource::new((resource).into_value_snapshot())
}

fn create(resource: Resource) -> Effect {
    Effect::Create(resolved(resource))
}

fn absolute(binding: &str) -> AbsoluteBindingAddress {
    carina_core::resource::absolute_binding_address_for_test(binding)
}

fn root_ref(binding: &str, attribute: &str) -> Value {
    carina_core::resource::AuthoredValue::resource_ref(binding, attribute, Vec::new())
        .resolve_root_for_test()
        .into_expanded()
        .expect("TUI fixture contains no parser placeholder")
}

#[test]
fn forgotten_generation_is_a_remove_row_in_the_tree() {
    let mut plan = Plan::new();
    let key = carina_core::resource::DeposedKey::new_unique();
    plan.abandon_deposed_generation(
        carina_core::resource::ResolvedResourceId::with_provider_identity(
            "mock",
            "test.resource",
            "a",
            None,
        ),
        key.clone(),
    );
    let app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.nodes.len(), 1);
    assert_eq!(app.nodes[0].symbol, "~");
    assert_eq!(app.nodes[0].kind, EffectKind::Update);
    assert_eq!(app.nodes[0].resource_type, "mock.test.resource");
    assert_eq!(
        app.nodes[0].name_part,
        format!("a {}", carina_core::plan_tree::abandoned_deposed_note(&key))
    );
    assert_eq!(app.plan_summary.remove, 1);
    assert_eq!(app.plan_summary.delete, 0);
}

#[test]
fn kept_object_notice_is_rendered_without_changes() {
    use carina_core::input_rules::{InputTypeContext, finalize_plan_for_test};
    use carina_core::live_readers::LiveReaders;
    use carina_core::planning_state::{
        PlanningCurrentKind, PlanningDeposedRow, PlanningStateRow, StatePlanEdits,
    };
    use carina_core::provider::{AppliedIdentifier, RawSavedAttrs};
    use carina_core::resource::{DeposedKey, ResolvedResourceId, StateDestroyDependencies};

    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "mock",
        ResourceSchema::new("test.resource")
            .attribute(AttributeSchema::optional("comment", AttributeType::string()).build())
            .validate()
            .unwrap(),
    );
    let r = resolved(Resource::with_provider("mock", "test.resource", "r", None));
    let mut e = Resource::with_provider("mock", "test.resource", "e", None).with_attribute(
        "comment",
        Value::Concrete(ConcreteValue::String("literal".into())),
    );
    e.directives.ignore_changes = vec![
        serde_json::from_value(serde_json::json!({
            "segments": [{ "kind": "attribute", "value": "comment" }]
        }))
        .expect("valid ignore_changes path"),
    ];
    let rows = [
        PlanningStateRow::from_persisted(
            r.resolved_id(),
            Some(AppliedIdentifier::new("r-current").unwrap()),
            PlanningCurrentKind::Applied,
            None,
            Default::default(),
            Default::default(),
            vec![PlanningDeposedRow::from_persisted(
                DeposedKey::new_unique(),
                "r-old".into(),
                None,
                Default::default(),
                Default::default(),
            )],
        ),
        PlanningStateRow::from_persisted(
            ResolvedResourceId::new(e.id.clone()),
            Some(AppliedIdentifier::new("e-id").unwrap()),
            PlanningCurrentKind::Applied,
            None,
            Default::default(),
            StateDestroyDependencies::from_test_dependencies([r.resolved_id()]),
            Vec::new(),
        ),
    ]
    .into_iter()
    .collect();
    let desired = [
        r.clone(),
        ResolvedResource::resolve_raw_fixture(e, &schemas).unwrap(),
    ];
    let mut plan = Plan::new();
    plan.add_deposed_rows(&rows, &[]);
    let readers = LiveReaders::new(
        &rows,
        std::iter::empty(),
        [],
        &desired,
        &[],
        &RawSavedAttrs::default().lift(&schemas),
        &schemas,
        &plan,
    );
    let checked = finalize_plan_for_test(plan)
        .check_inputs_with_types(
            &schemas,
            &HashMap::new(),
            &InputTypeContext::empty(),
            &readers,
        )
        .unwrap();
    let historical = HistoricalDisplayAttributes::empty();
    let classified = carina_core::classified_plan::ClassifiedPlan::from_checked(
        &checked,
        &carina_core::data_source_value::ExecutableDataSourceValues::empty(),
        &historical,
    )
    .unwrap();
    let notice = concat!(
        "# mock.test.resource.r: the old object is kept, because ",
        "`mock.test.resource.e` still uses it through \"comment\" (in ignore_changes). ",
        "It is deleted once nothing uses it.",
    );
    let (schemas, provider) = carina_core::provider::comparison_fixture_for_test(
        &schemas,
        desired.iter().map(|resource| &resource.id),
    );
    let mut app = App::new(
        &classified,
        &schemas,
        &historical,
        None,
        &provider,
        carina_core::detail_rows::DetailComparisons::RecordedEffects,
        OtherChanges::Absent,
    )
    .unwrap();
    assert_eq!(app.nodes.len(), 1);
    assert_eq!(app.nodes[0].name_part, notice);
    assert_eq!(app.plan_summary.create, 0);
    assert_eq!(app.plan_summary.delete, 0);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(240, 16)).unwrap();
    terminal
        .draw(|frame| crate::ui::draw(frame, &mut app))
        .unwrap();
    let rendered = crate::test_utils::buffer_to_string(terminal.backend().buffer());
    assert!(rendered.contains(notice), "{rendered}");
}

#[test]
fn app_from_empty_plan() {
    let plan = Plan::new();
    let app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.nodes.len(), 0);
    assert_eq!(app.selected, 0);
}

#[test]
fn app_from_plan_with_effects() {
    let mut plan = Plan::new();
    plan.add(create(Resource::new("s3.Bucket", "my-bucket")));
    plan.add(Effect::Delete {
        id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "s3.Bucket",
            "old-bucket",
        )),
        identifier: crate::fixture_applied_identifier("old-bucket-id"),
        generation: carina_core::effect::EffectGeneration::Current,
        directives: Directives::default(),
        binding: None,
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.nodes.len(), 2);
    assert_eq!(app.nodes[0].symbol, "+");
    assert_eq!(app.nodes[0].kind, EffectKind::Create);
    assert_eq!(app.nodes[1].symbol, "-");
    assert_eq!(app.nodes[1].kind, EffectKind::Delete);
}

/// carina#3332: a state-only `Remove` node must NOT use the `x`
/// symbol (shape-collision with `✗`) and must NOT use
/// `EffectKind::Delete` (which renders the row red — same family as
/// the failure indicator). Pinned shape: `~` + `EffectKind::Update`
/// so the row colors yellow, matching the CLI plan-tree fix.
#[test]
fn remove_effect_uses_non_failure_symbol_and_kind() {
    let mut plan = Plan::new();
    plan.add(Effect::Remove {
        id: carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "aws.route53.RecordSet",
            "aws_route53_record_set_7059de08",
        )),
    });

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.nodes.len(), 1);
    assert_ne!(
        app.nodes[0].symbol, "x",
        "Remove must not use the `x` glyph — it shape-collides with `✗`"
    );
    assert_eq!(app.nodes[0].symbol, "~");
    assert_ne!(
        app.nodes[0].kind,
        EffectKind::Delete,
        "Remove must not use EffectKind::Delete — that paints the row red \
         and re-introduces the misread the symbol fix removed"
    );
    assert_eq!(app.nodes[0].kind, EffectKind::Update);
}

#[test]
fn removed_plan_shows_each_abandoned_deposed_generation() {
    let mut plan = Plan::new();
    let id = carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
        "mock.test.resource",
        "r1",
    ));
    let key = carina_core::resource::DeposedKey::new_unique();
    let key_text = key.to_string();
    plan.add(Effect::Remove { id: id.clone() });
    plan.abandon_deposed_generation(id, key);

    let app = App::for_plan(&plan, &SchemaRegistry::new());

    assert_eq!(app.nodes.len(), 1);
    assert!(app.nodes[0].effect_label.contains("r1"));
    carina_core::assert_differ_eq!(
        app.nodes[0].detail_rows,
        vec![DetailRow::Text {
            text: format!("abandon deposed generation `{key_text}`"),
        }]
    );
}

#[test]
fn deferred_create_uses_create_symbol_and_kind() {
    let template_resource =
        Resource::with_provider("aws", "route53.Record", "validation_records", None)
            .with_absolute_binding(absolute("validation_records"));
    let deferred = DeferredForExpression::new(
        None,
        1,
        "for (_, opt) in cert.domain_validation_options".to_string(),
        carina_core::parser::DeferredForTarget::bound(
            carina_core::resource::absolute_binding_address_for_test("validation_records"),
        )
        .expect("fixture binding is valid"),
        root_ref("cert", "domain_validation_options"),
        ForBinding::Indexed("_".into(), "opt".to_string()),
        template_resource,
    );

    let mut plan = Plan::new();
    plan.add(Effect::DeferredCreate(crate::compiled_loop_fixture(
        Box::new(deferred),
    )));

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.nodes.len(), 1);
    assert_eq!(app.nodes[0].symbol, "+");
    assert_eq!(app.nodes[0].kind, EffectKind::Create);
    assert_eq!(app.plan_summary.deferred.len(), 1);
    assert!(app.summary.contains("0 to create"));
}

#[test]
fn navigation() {
    let mut plan = Plan::new();
    plan.add(create(Resource::new("s3.Bucket", "a")));
    plan.add(create(Resource::new("s3.Bucket", "b")));
    plan.add(create(Resource::new("s3.Bucket", "c")));

    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.selected, 0);

    app.move_down();
    assert_eq!(app.selected, 1);

    app.move_down();
    assert_eq!(app.selected, 2);

    // Should not go past end
    app.move_down();
    assert_eq!(app.selected, 2);

    app.move_up();
    assert_eq!(app.selected, 1);

    app.move_up();
    assert_eq!(app.selected, 0);

    // Should not go before start
    app.move_up();
    assert_eq!(app.selected, 0);
}

#[test]
fn update_effect_has_detail_rows() {
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::fixture_applied_identifier("my-bucket-id"),
        from: Box::new(
            State::existing(
                ResourceId::with_identity("s3.Bucket", "my-bucket"),
                [(
                    "versioning".to_string(),
                    Value::Concrete(ConcreteValue::String("Disabled".into())),
                )]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
            )
            .with_identifier("my-bucket-id"),
        ),
        to: resolved(Resource::new("s3.Bucket", "my-bucket").with_attribute(
            "versioning",
            Value::Concrete(ConcreteValue::String("Enabled".into())),
        )),
        changed_attributes: vec!["versioning".to_string()],
    });

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.nodes[0].kind, EffectKind::Update);
    // Should have a Changed detail row for versioning
    assert!(
        app.nodes[0]
            .detail_rows
            .iter()
            .any(|r| matches!(r, DetailRow::Changed { key, .. } if key == "versioning"))
    );
}

#[test]
fn whole_value_list_uses_whole_value_detail_row() {
    let rule = |description: Option<&str>| {
        let mut fields = indexmap::IndexMap::from([(
            "port".to_string(),
            Value::Concrete(ConcreteValue::Int(80)),
        )]);
        if let Some(description) = description {
            fields.insert(
                "description".to_string(),
                Value::Concrete(ConcreteValue::String(description.to_string().into())),
            );
        }
        Value::Concrete(ConcreteValue::Map(fields))
    };
    let id = ResourceId::with_identity("test.Listener", "listener");
    let from = State::existing(
        id.clone(),
        HashMap::from([(
            "rules".to_string(),
            Value::Concrete(ConcreteValue::List(vec![rule(Some("web")), rule(None)])),
        )]),
    )
    .with_identifier("listener-id");
    let to = resolved(Resource::new("test.Listener", "listener").with_attribute(
        "rules",
        Value::Concrete(ConcreteValue::List(vec![rule(None), rule(None)])),
    ));
    let authored = carina_core::explicit::ExplicitFields::Struct {
        children: to
            .attributes
            .iter()
            .map(|(key, value)| (key.clone(), carina_core::explicit::build_from_value(value)))
            .collect(),
    };
    let mut plan = Plan::new();
    plan.add(Effect::Update {
        identifier: crate::fixture_applied_identifier("listener-id"),
        from: Box::new(from.to_snapshot()),
        to,
        changed_attributes: vec!["rules".to_string()],
    });
    let pending = carina_core::explicit::PendingRemovals::try_new([vec![
        "rules".to_string(),
        "description".to_string(),
    ]])
    .unwrap();
    let prev_explicit = HashMap::from([(
        id.clone(),
        stored_authoring_fixture(authored, Some(pending)).view(),
    )]);

    let rule_type = AttributeType::list(AttributeType::struct_(
        "ListenerRule",
        vec![
            StructField::required("port", AttributeType::int()).build(),
            StructField::optional("description", AttributeType::string()).build(),
        ],
    ));
    let mut schemas = SchemaRegistry::new();
    schemas.insert(
        "",
        ResourceSchema::new("test.Listener")
            .attribute(AttributeSchema::optional("rules", rule_type).build())
            .validate()
            .expect("listener schema must be valid"),
    );
    let (schemas, provider) =
        carina_core::provider::comparison_fixture_for_test(&schemas, std::iter::once(&id));
    let historical_display = HistoricalDisplayAttributes::for_test_plan(&plan);
    let app = App::new(
        &carina_core::classified_plan::ClassifiedPlan::for_test_plan(&plan),
        &schemas,
        &historical_display,
        Some(&prev_explicit),
        &provider,
        carina_core::detail_rows::DetailComparisons::Planning(
            &carina_core::references::prepare_empty_for_tests(),
        ),
        carina_core::detail_rows::OtherChanges::Present,
    )
    .expect("whole-value display must use the production app constructor");
    assert!(matches!(
        app.nodes[0].detail_rows.as_slice(),
        [DetailRow::Changed { key, .. }] if key == "rules"
    ));
}

#[test]
fn host_metadata_fields_are_not_rendered_as_attributes() {
    let mut plan = Plan::new();
    plan.add(create(
        Resource::new("s3.Bucket", "my-bucket")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("test".into())),
            )
            .with_absolute_binding(absolute("my_bucket"))
            .with_module_source(carina_core::resource::ModuleSource::Root),
    ));

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    // Binding and module source live on typed fields, so only "name" appears.
    let attr_rows: Vec<_> = app.nodes[0]
        .detail_rows
        .iter()
        .filter(|r| matches!(r, DetailRow::Attribute { .. }))
        .collect();
    assert_eq!(attr_rows.len(), 1);
    assert!(matches!(&attr_rows[0], DetailRow::Attribute { key, .. } if key == "name"));
}

#[test]
fn format_value_display() {
    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
            "hello".into(),
        ))),
        "'hello'"
    );
    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::Int(42))),
        "42"
    );
    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::Bool(true))),
        "true"
    );
    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::List(
            vec![
                Value::Concrete(ConcreteValue::Int(1)),
                Value::Concrete(ConcreteValue::Int(2))
            ]
        ))),
        "[1, 2]"
    );
}

#[test]
fn tree_structure_with_dependencies() {
    // Create a plan where subnet depends on vpc via ResourceRef
    let resources = vec![
        Resource::new("ec2.Vpc", "my-vpc")
            .with_absolute_binding(absolute("vpc"))
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            ),
        Resource::new("ec2.Subnet", "my-subnet")
            .with_absolute_binding(absolute("subnet"))
            .with_attribute("vpc_id", root_ref("vpc", "vpc_id")),
    ];
    let plan = crate::create_plan_fixture(resources);

    let app = App::for_plan(&plan, &SchemaRegistry::new());

    // VPC should be root (depth 0) with subnet as child
    assert_eq!(app.nodes[0].depth, 0);
    assert!(app.nodes[0].parent.is_none());
    assert_eq!(app.nodes[0].children, vec![1]);

    // Subnet should be child (depth 1) with VPC as parent
    assert_eq!(app.nodes[1].depth, 1);
    assert_eq!(app.nodes[1].parent, Some(0));
    assert!(app.nodes[1].children.is_empty());
}

#[test]
fn selected_node_returns_correct_node() {
    let mut plan = Plan::new();
    plan.add(create(
        Resource::new("s3.Bucket", "my-bucket").with_attribute(
            "name",
            Value::Concrete(ConcreteValue::String("test".into())),
        ),
    ));

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    let node = app.selected_node().unwrap();
    assert_eq!(node.kind, EffectKind::Create);
    // Detail rows should contain the name attribute
    assert!(!node.detail_rows.is_empty());
}

#[test]
fn toggle_focus_switches_panels() {
    let mut plan = Plan::new();
    plan.add(create(Resource::new("s3.Bucket", "a")));
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    assert_eq!(app.focused_panel, FocusedPanel::Tree);
    app.toggle_focus();
    assert_eq!(app.focused_panel, FocusedPanel::Detail);
    app.toggle_focus();
    assert_eq!(app.focused_panel, FocusedPanel::Tree);
}

#[test]
fn detail_scroll_up_down() {
    let mut plan = Plan::new();
    plan.add(create(Resource::new("s3.Bucket", "a")));
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    assert_eq!(app.detail_scroll, 0);
    app.detail_scroll_down();
    assert_eq!(app.detail_scroll, 1);
    app.detail_scroll_down();
    assert_eq!(app.detail_scroll, 2);
    app.detail_scroll_up();
    assert_eq!(app.detail_scroll, 1);
    app.detail_scroll_up();
    assert_eq!(app.detail_scroll, 0);
    // Should not underflow
    app.detail_scroll_up();
    assert_eq!(app.detail_scroll, 0);
}

#[test]
fn detail_scroll_resets_on_navigation() {
    let mut plan = Plan::new();
    plan.add(create(Resource::new("s3.Bucket", "a")));
    plan.add(create(Resource::new("s3.Bucket", "b")));
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    app.detail_scroll = 5;
    app.move_down();
    assert_eq!(app.detail_scroll, 0);

    app.detail_scroll = 3;
    app.move_up();
    assert_eq!(app.detail_scroll, 0);
}

#[test]
fn tree_scroll_cursor_moves_within_visible_area_before_scrolling() {
    // Create a plan with 10 items
    let mut plan = Plan::new();
    for i in 0..10 {
        plan.add(create(Resource::new(
            "s3.Bucket",
            carina_core::resource::ResourceIdentity::try_from(format!("bucket-{i}")).unwrap(),
        )));
    }
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    // Simulate a visible area of 5 items
    app.tree_area_height = 5;

    // Move down from 0 to 4: no scrolling needed (items 0-4 fit in view)
    for i in 1..=4 {
        app.move_down();
        assert_eq!(app.selected, i);
        assert_eq!(app.tree_scroll_offset, 0, "should not scroll at item {}", i);
    }

    // Move down to 5: now scroll offset should advance to 1
    app.move_down();
    assert_eq!(app.selected, 5);
    assert_eq!(app.tree_scroll_offset, 1);

    // Move down to 9
    for _ in 6..=9 {
        app.move_down();
    }
    assert_eq!(app.selected, 9);
    assert_eq!(app.tree_scroll_offset, 5); // items 5-9 visible

    // Now move up: cursor moves within visible area without scrolling
    app.move_up(); // selected=8, still in view (5-9)
    assert_eq!(app.selected, 8);
    assert_eq!(app.tree_scroll_offset, 5);

    app.move_up(); // selected=7
    assert_eq!(app.selected, 7);
    assert_eq!(app.tree_scroll_offset, 5);

    app.move_up(); // selected=6
    assert_eq!(app.selected, 6);
    assert_eq!(app.tree_scroll_offset, 5);

    app.move_up(); // selected=5, still at top of view
    assert_eq!(app.selected, 5);
    assert_eq!(app.tree_scroll_offset, 5);

    // Move up past the top of visible area: scroll offset decreases
    app.move_up(); // selected=4, scroll_offset=4
    assert_eq!(app.selected, 4);
    assert_eq!(app.tree_scroll_offset, 4);

    app.move_up(); // selected=3, scroll_offset=3
    assert_eq!(app.selected, 3);
    assert_eq!(app.tree_scroll_offset, 3);
}

#[test]
fn tree_scroll_zero_height_does_not_scroll_on_move_down() {
    // When tree_area_height is 0 (before first render), move_down should not scroll
    let mut plan = Plan::new();
    plan.add(create(Resource::new("s3.Bucket", "a")));
    plan.add(create(Resource::new("s3.Bucket", "b")));
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    assert_eq!(app.tree_area_height, 0);

    app.move_down();
    assert_eq!(app.selected, 1);
    assert_eq!(app.tree_scroll_offset, 0);
}

/// Helper to build a plan with vpc -> subnet dependency tree for filter tests.
fn make_tree_plan() -> Plan {
    let mut plan = Plan::new();
    plan.add(create(
        Resource::new("ec2.Vpc", "my-vpc")
            .with_absolute_binding(absolute("vpc"))
            .with_attribute(
                "cidr_block",
                Value::Concrete(ConcreteValue::String("10.0.0.0/16".into())),
            ),
    ));
    plan.add(create(
        Resource::new("ec2.Subnet", "my-subnet")
            .with_absolute_binding(absolute("subnet"))
            .with_attribute("vpc_id", root_ref("vpc", "vpc_id")),
    ));
    plan.add(create(
        Resource::new("s3.Bucket", "my-bucket").with_absolute_binding(absolute("bucket")),
    ));
    plan
}

#[test]
fn filter_mode_hides_non_matching_nodes() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    // Before search, all 3 nodes visible
    assert_eq!(app.visible_count(), 3);

    // Search for "subnet" - should show subnet + its parent vpc
    app.search_query = "subnet".to_string();
    app.update_search_matches();

    let visible = app.visible_nodes();
    assert_eq!(visible.len(), 2); // vpc (ancestor) + subnet (match)

    // The s3.bucket should not be visible
    for &idx in &visible {
        assert_ne!(app.nodes[idx].resource_type, "s3.Bucket");
    }
}

#[test]
fn filter_mode_ancestor_shown_dimmed() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    app.search_query = "subnet".to_string();
    app.update_search_matches();

    let visible = app.visible_nodes();
    // vpc is ancestor-only (dimmed)
    let vpc_idx = visible
        .iter()
        .find(|&&idx| app.nodes[idx].resource_type == "ec2.Vpc")
        .unwrap();
    assert!(app.is_ancestor_only(*vpc_idx));

    // subnet is a match (not dimmed)
    let subnet_idx = visible
        .iter()
        .find(|&&idx| app.nodes[idx].resource_type == "ec2.Subnet")
        .unwrap();
    assert!(!app.is_ancestor_only(*subnet_idx));
}

#[test]
fn filter_mode_clear_query_restores_all() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    app.search_query = "subnet".to_string();
    app.update_search_matches();
    assert_eq!(app.visible_count(), 2);

    // Clear query
    app.search_query.clear();
    app.update_search_matches();
    assert_eq!(app.visible_count(), 3);
}

#[test]
fn filter_mode_no_matches_shows_all() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    app.search_query = "zzz_nonexistent".to_string();
    app.update_search_matches();

    // When nothing matches, show all nodes (don't hide everything)
    assert_eq!(app.visible_count(), 3);
}

#[test]
fn filter_mode_search_matches_are_non_ancestor_indices() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());

    app.search_query = "subnet".to_string();
    app.update_search_matches();

    // search_matches should contain only the visible index of the subnet node
    assert_eq!(app.search_matches.len(), 1);
    let visible = app.visible_nodes();
    let match_vis_idx = app.search_matches[0];
    let match_node_idx = visible[match_vis_idx];
    assert_eq!(app.nodes[match_node_idx].resource_type, "ec2.Subnet");
}

#[test]
fn tab_complete_basic() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    app.search_active = true;
    app.search_query = "sub".to_string();

    app.tab_complete();

    // "sub" matches both "ec2.Subnet" (resource type) and "subnet" (binding);
    // sorted alphabetically, "ec2.Subnet" comes first
    assert_eq!(app.search_query, "ec2.Subnet");
}

#[test]
fn tab_complete_cycles_candidates() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    app.search_active = true;
    app.search_query = "ec2".to_string();

    // First tab: should complete to first candidate starting with "ec2"
    app.tab_complete();
    let first = app.search_query.clone();

    // Second tab: should cycle to next candidate
    app.tab_complete();
    let second = app.search_query.clone();

    // There are two resource types: ec2.subnet and ec2.vpc
    assert!(first.starts_with("ec2"));
    assert!(second.starts_with("ec2"));
    assert_ne!(first, second);
}

#[test]
fn tab_complete_no_match() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    app.search_active = true;
    app.search_query = "zzz".to_string();

    app.tab_complete();

    // No candidates match, query unchanged
    assert_eq!(app.search_query, "zzz");
}

#[test]
fn tab_complete_empty_query() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    app.search_active = true;
    app.search_query = String::new();

    app.tab_complete();

    // Empty query should not complete
    assert!(app.search_query.is_empty());
}

#[test]
fn tab_complete_case_insensitive() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    app.search_active = true;
    app.search_query = "SUB".to_string();

    app.tab_complete();

    // "SUB" matches "ec2.Subnet" and "subnet" case-insensitively;
    // sorted alphabetically, "ec2.Subnet" comes first
    assert_eq!(app.search_query, "ec2.Subnet");
}

#[test]
fn tab_complete_matches_middle_of_word() {
    let plan = make_tree_plan();
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    app.search_active = true;
    app.search_query = "net".to_string();

    app.tab_complete();

    // "net" matches "ec2.Subnet" (resource type) and "subnet" (binding)
    // via contains; sorted alphabetically, "ec2.Subnet" comes first
    assert_eq!(app.search_query, "ec2.Subnet");
}

#[test]
fn tab_complete_with_provider_prefix() {
    // Resource types with provider prefix (e.g., "awscc.ec2.Vpc")
    let mut plan = Plan::new();
    plan.add(create(
        Resource::with_provider("awscc", "ec2.Vpc", "my-vpc", None)
            .with_absolute_binding(absolute("vpc")),
    ));
    plan.add(create(
        Resource::with_provider("awscc", "ec2.Subnet", "my-subnet", None)
            .with_absolute_binding(absolute("subnet")),
    ));
    let mut app = App::for_plan(&plan, &SchemaRegistry::new());
    app.search_active = true;
    app.search_query = "ec".to_string();

    app.tab_complete();

    // Should match resource types containing "ec" even with provider prefix
    assert!(
        app.search_query.contains("ec2"),
        "expected query to contain 'ec2', got '{}'",
        app.search_query
    );
}

#[test]
fn format_value_preserves_strings_that_resemble_enum_identifiers() {
    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
            "awscc.ec2.vpc_endpoint.VpcEndpointType.Interface"
                .to_string()
                .into()
        ))),
        "'awscc.ec2.vpc_endpoint.VpcEndpointType.Interface'"
    );

    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
            "aws.s3.VersioningStatus.Enabled".into()
        ))),
        "'aws.s3.VersioningStatus.Enabled'"
    );

    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
            "aws.Region.ap_northeast_1".into()
        ))),
        "'aws.Region.ap_northeast_1'"
    );

    // Regular string should be quoted as-is
    assert_eq!(
        format_value(&Value::<NoPlaceholder>::Concrete(ConcreteValue::String(
            "my-bucket".into(),
        ))),
        "'my-bucket'"
    );

    // ResourceRef should NOT be resolved (not a DSL enum)
    assert_eq!(format_value(&root_ref("vpc", "vpc_id")), "vpc.vpc_id");
}

#[test]
fn create_effect_attributes_preserve_dotted_string_values() {
    let mut plan = Plan::new();
    plan.add(create(
        Resource::new("ec2.vpc_endpoint", "my-endpoint")
            .with_attribute(
                "name",
                Value::Concrete(ConcreteValue::String("A.json".into())),
            )
            .with_attribute("vpc_id", root_ref("vpc", "vpc_id")),
    ));

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    let node = &app.nodes[0];

    let string_row = node
        .detail_rows
        .iter()
        .find(|r| matches!(r, DetailRow::Attribute { key, .. } if key == "name"))
        .expect("name detail row should exist");
    assert!(
        matches!(string_row, DetailRow::Attribute { value, .. } if value.plain() == "'A.json'")
    );

    // ResourceRef should remain unresolved
    let ref_row = node
        .detail_rows
        .iter()
        .find(|r| matches!(r, DetailRow::Attribute { key, .. } if key == "vpc_id"))
        .expect("vpc_id detail row should exist");
    assert!(matches!(ref_row, DetailRow::Attribute { value, .. } if value.plain() == "vpc.vpc_id"));
}

#[test]
fn move_suppressed_when_update_exists_for_same_target() {
    let mut plan = Plan::new();
    // Move from old name to new name
    plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
        carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "s3.Bucket",
            "old-name",
        )),
        carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "s3.Bucket",
            "new-name",
        )),
        None,
    )));
    // Update for the same target
    plan.add(Effect::Update {
        identifier: crate::fixture_applied_identifier("new-name-id"),
        from: Box::new(
            State::existing(
                ResourceId::with_identity("s3.Bucket", "new-name"),
                [(
                    "versioning".to_string(),
                    Value::Concrete(ConcreteValue::String("Disabled".into())),
                )]
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>(),
            )
            .with_identifier("new-name-id"),
        ),
        to: resolved(Resource::new("s3.Bucket", "new-name").with_attribute(
            "versioning",
            Value::Concrete(ConcreteValue::String("Enabled".into())),
        )),
        changed_attributes: vec!["versioning".to_string()],
    });

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    // Move should be suppressed; only the Update node should remain
    assert_eq!(app.nodes.len(), 1);
    assert_eq!(app.nodes[0].kind, EffectKind::Update);
}

#[test]
fn pure_move_not_suppressed() {
    let mut plan = Plan::new();
    plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
        carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "s3.Bucket",
            "old-name",
        )),
        carina_core::resource::ResolvedResourceId::new(ResourceId::with_identity(
            "s3.Bucket",
            "new-name",
        )),
        None,
    )));

    let app = App::for_plan(&plan, &SchemaRegistry::new());
    // Pure move (no Update/Replace for same target) should be kept
    assert_eq!(app.nodes.len(), 1);
    assert_eq!(app.nodes[0].symbol, "->");
    assert!(
        app.nodes[0].effect_label.contains("old-name")
            && app.nodes[0].effect_label.contains("->")
            && app.nodes[0].effect_label.contains("new-name"),
        "move search text lost its source or destination: {}",
        app.nodes[0].effect_label,
    );
}

fn deferred_child_takeover_plan() -> Plan {
    let template = DeferredForExpression::new(
        None, 1, "for (_, opt) in cert.records".into(),
        carina_core::parser::DeferredForTarget::bound(absolute("rs")).unwrap(),
        root_ref("cert", "records"), ForBinding::Indexed("_".into(), "opt".into()),
        Resource::<carina_core::resource::ModuleSource, carina_core::resource::LoopSlot>::with_provider("aws", "route53.Record", "rs", None).with_absolute_binding(absolute("rs")),
    );
    let mut plan = Plan::new();
    plan.add(Effect::DeferredCreate(crate::compiled_loop_fixture(
        Box::new(template),
    )));
    let id = |address| {
        carina_core::resource::ResolvedResourceId::with_provider_identity(
            "aws",
            "route53.Record",
            address,
            None,
        )
    };
    plan.add(Effect::Move(carina_core::effect::MoveEdge::for_test(
        id("old"),
        id("rs[0]"),
        None,
    )));
    plan.add(Effect::Import {
        id: id("rs[1]"),
        identifier: Value::Concrete(ConcreteValue::String("existing-id".into())),
    });
    plan
}

#[test]
fn deferred_child_moves_and_imports_remain_visible() {
    let schemas = SchemaRegistry::new();
    let plan = deferred_child_takeover_plan().admit(&schemas).unwrap();
    assert_eq!(plan.effects().len(), 1);
    let app = App::for_plan(&plan, &schemas);
    assert_eq!(app.nodes.len(), 3);
    assert!(
        app.nodes
            .iter()
            .any(|node| node.name_part == "rs[0]" && node.symbol == "->")
    );
    assert!(
        app.nodes
            .iter()
            .any(|node| node.name_part == "rs[1]" && node.symbol == "<-")
    );
    assert!(app.summary.contains("1 to import"), "{}", app.summary);
    assert!(app.summary.contains("1 to move"), "{}", app.summary);
}

#[test]
fn completed_reads_and_deferred_child_takeovers_select_their_own_details() {
    use carina_core::data_source_value::{DataSourceValue, DataSourceValues};
    use carina_core::resource::{DataSource, ResolvedDataSource, SnapshotState};
    use carina_core::value::{ObservationInputs, ObservationState};
    use crossterm::event::KeyCode;

    let source = DataSource::with_provider("mock", "iam.Roles", "q", None);
    let mut plan = Plan::new();
    plan.add(Effect::Read {
        resource: ResolvedDataSource::collect_resolved(vec![source.clone()])
            .unwrap()
            .pop()
            .unwrap(),
    });
    for effect in deferred_child_takeover_plan().effects().iter().cloned() {
        plan.add(effect);
    }
    let schemas = SchemaRegistry::new();
    let plan = plan.admit(&schemas).unwrap();
    assert_eq!(plan.effects().len(), 2);
    let values = DataSourceValues::from_data_sources(&[source], |source| {
        DataSourceValue::read(SnapshotState::existing(
            source.id.clone(),
            BTreeMap::from([(
                "result".to_string(),
                Value::Concrete(ConcreteValue::String("read-result".into())).to_snapshot(),
            )]),
        ))
    });
    let observations = ObservationState::empty_for_test()
        .protect(ObservationInputs::Plan {
            plan: &plan,
            current: &HashMap::new(),
            deleted: &HashMap::new(),
            reads: values.observed_reads(),
        })
        .unwrap();
    let historical = HistoricalDisplayAttributes::from_observations(&plan, &observations).unwrap();
    let classified =
        ClassifiedPlan::new(&plan, &values.into_executable().unwrap(), &historical).unwrap();
    assert_eq!(classified.completed_reads()[0].index(), 0);
    let (schemas, provider) = carina_core::provider::comparison_fixture_for_test(
        &schemas,
        plan.effects().iter().map(Effect::resource_id),
    );
    let mut app = App::new(
        &classified,
        &schemas,
        &historical,
        None,
        &provider,
        carina_core::detail_rows::DetailComparisons::RecordedEffects,
        OtherChanges::Present,
    )
    .unwrap();
    assert_eq!(app.nodes.len(), 5);
    assert_eq!(app.visible_count(), 5);
    assert_eq!(app.plan_summary.read, 0);

    crate::handle_key(&mut app, KeyCode::Down);
    let moved = app.selected_node().unwrap();
    assert_eq!(moved.name_part, "rs[0]");
    assert_eq!(moved.symbol, "->");
    assert!(moved.detail_rows.is_empty());

    crate::handle_key(&mut app, KeyCode::Down);
    let imported = app.selected_node().unwrap();
    assert_eq!(imported.name_part, "rs[1]");
    assert_eq!(imported.symbol, "<-");
    assert!(matches!(
        imported.detail_rows.as_slice(),
        [DetailRow::Attribute { key, value, .. }]
            if key == "id" && value.plain() == "existing-id"
    ));

    crate::handle_key(&mut app, KeyCode::Down);
    let group_index = app.selected_node_idx().unwrap();
    let group = app.selected_node().unwrap();
    assert_eq!(group.effect_label, "Data sources read during plan:");
    assert!(group.detail_rows.is_empty());
    assert_eq!(group.children.len(), 1);

    crate::handle_key(&mut app, KeyCode::Down);
    let read = app.selected_node().unwrap();
    assert_eq!(read.name_part, "q");
    assert_eq!(read.symbol, "<=");
    assert_eq!(read.parent, Some(group_index));
    assert!(matches!(
        read.detail_rows.as_slice(),
        [DetailRow::Attribute { key, value, .. }]
            if key == "result" && value.plain() == "'read-result'"
    ));
}

fn stored_authoring_fixture(
    explicit: carina_core::explicit::ExplicitFields,
    pending_removals: Option<carina_core::explicit::PendingRemovals>,
) -> carina_core::explicit::StoredExplicit {
    let row: carina_core::state_document::DecodedResourceState =
        serde_json::from_value(serde_json::json!({
            "resource_type": "test.Resource",
            "identity": "fixture",
            "provider": "mock",
            "current": { "kind": "none" },
            "explicit": explicit,
            "pending_removals": pending_removals,
        }))
        .unwrap();
    row.stored_explicit
}
