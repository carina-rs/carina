use super::*;
use carina_core::effect::MoveEdge;
use carina_core::resource::{ConcreteValue, Directives, SavedModuleSource, SavedResolvedResource};

fn assemble<S: Clone>(
    inputs: &ApplyStateSaveInputs<S>,
    state: StateFile,
    result: &CheckpointResult<S>,
) -> Result<StateFile, AppError> {
    let (state, failures) = inputs.build_state(state, result).into_parts();
    if let Some(failure) = failures.into_iter().next() {
        return Err(failure.into_cause());
    }
    Ok(state)
}

fn resource(name: &'static str, provider_instance: Option<&str>) -> ResolvedResource {
    ResolvedResource::collect_resolved([Resource::with_provider(
        "mock",
        "test.resource",
        name,
        provider_instance.map(str::to_owned),
    )
    .with_attribute("name", Value::Concrete(ConcreteValue::String(name.into())))
    .with_test_binding(name)])
    .expect("fixture identity resolves")
    .remove(0)
}

fn prior_state(name: &'static str, provider_instance: Option<&str>, identifier: &str) -> StateFile {
    let mut state = StateFile::new();
    state
        .upsert_resource(
            ResourceState::try_applied("test.resource", name, "mock", identifier)
                .expect("fixture identifier is non-empty")
                .with_provider_instance_for_test(provider_instance.map(str::to_owned)),
        )
        .expect("fixture row is valid");
    state
}

fn complete_create<S>(resource: &ResolvedResource<S>, identifier: &str) -> Applied {
    Applied::Complete {
        state: SnapshotState::existing(resource.id.clone(), []).with_identifier(identifier),
        request: AcceptedRequest::from_create_permit_for_test(
            &carina_core::test_utils::prepared_write::create_permit(resource.as_resource()),
        ),
    }
}

fn moved_replacement_plan(
    source: &ResolvedResource,
    destination: &ResolvedResource,
    create_before_destroy: bool,
) -> Plan<SavedModuleSource> {
    // Keep the delete at the origin through the saved-plan fixture boundary.
    // Ordinary moved planning rebinds current state to the destination first.
    let mut plan = Plan::new();
    plan.add(Effect::Delete {
        id: source.resolved_id(),
        identifier: crate::fixture_applied_identifier("old-id"),
        generation: EffectGeneration::Current,
        directives: Directives::default(),
        binding: source.binding.clone(),
        dependencies: Default::default(),
        explicit_dependencies: Default::default(),
        blocked_by_updates: Default::default(),
    });
    plan.add(Effect::Create(destination.clone()));
    plan.add(Effect::Move(MoveEdge::for_test(
        source.resolved_id(),
        destination.resolved_id(),
        None,
    )));
    let mut encoded = serde_json::to_value(&plan).expect("fixture plan serializes");
    encoded["replace_display"] = serde_json::json!([{
        "create_idx": 1,
        "delete_idx": 0,
        "create_before_destroy": create_before_destroy,
        "changed_create_only": ["name"],
        "cascade_ref_hints": [],
        "previous_attributes": source.attributes,
    }]);
    let snapshot = serde_json::from_value::<carina_core::plan::UnresolvedSavedPlan>(encoded)
        .expect("replacement metadata deserializes")
        .resolve_with_schemas(&SchemaRegistry::new())
        .expect("fixture identities resolve");
    carina_core::value::rehydrate_plan_desired_secrets(
        &snapshot,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        carina_core::parser::ExpandedInferredFile::default().deferred_for_expressions(),
    )
    .expect("ordinary desired fixtures cross the snapshot boundary")
}

fn deposed_generations(state: &StateFile) -> Vec<(ResolvedResourceId, String, Option<String>)> {
    state
        .resources()
        .iter()
        .flat_map(|row| {
            row.deposed.iter().map(move |generation| {
                (
                    row.id(),
                    generation.identifier.clone(),
                    generation.provider_instance.clone(),
                )
            })
        })
        .collect()
}

#[test]
fn normal_displaced_equal_identifier_skips_across_provider_instances() {
    // The normal path keeps main's judgement: equal identifiers skip a depose
    // even when the persisted row belongs to another provider instance.
    let desired = resource("target", Some("new"));
    let mut plan = Plan::new();
    plan.add(Effect::Create(desired.clone()));
    let removals = explicit_removals_for_test(&plan);
    let inputs = ApplyStateSaveInputs::new_for_test(
        vec![desired.clone()],
        plan,
        SchemaRegistry::new(),
        None,
        removals,
    );
    let mut result = ExecutionResult::empty();
    result
        .applied_states
        .insert(desired.id.clone(), complete_create(&desired, "shared-id"));

    let state = assemble(
        &inputs,
        prior_state("target", Some("old"), "shared-id"),
        &carina_core::test_utils::execution_checkpoint(result),
    )
    .expect("ordinary create writeback must not fail a row");

    assert_eq!(state.resources().len(), 1);
    let row = state.find_resource_for_id(&desired.id).unwrap();
    assert_eq!(row.id(), desired.resolved_id());
    assert_eq!(row.identifier().unwrap().as_str(), "shared-id");
    assert_eq!(deposed_generations(&state), vec![]);
}

#[test]
fn normal_displaced_successful_move_origin_delete_does_not_suppress_depose() {
    // The normal path keeps main's judgement: only a successful delete at the
    // destination suppresses its displaced depose, not a delete at the origin.
    let source = resource("source", None);
    let desired = resource("target", None);
    let plan = moved_replacement_plan(&source, &desired, false);
    let desired = SavedResolvedResource::from(desired);
    let removals = explicit_removals_for_test(&plan);
    let inputs = ApplyStateSaveInputs::new_for_test(
        vec![desired.clone()],
        plan,
        SchemaRegistry::new(),
        None,
        removals,
    );
    let mut result = ExecutionResult::empty();
    result
        .applied_states
        .insert(desired.id.clone(), complete_create(&desired, "new-id"));
    result
        .successfully_deleted
        .insert(DeletedInstanceKey::current(source.id.clone(), "old-id"));

    let state = assemble(
        &inputs,
        prior_state("source", None, "old-id"),
        &carina_core::test_utils::execution_checkpoint(result),
    )
    .expect("successful moved replacement writeback must not fail a row");

    assert_eq!(state.resources().len(), 1);
    assert!(state.find_resource_for_id(&source.id).is_none());
    let row = state.find_resource_for_id(&desired.id).unwrap();
    assert_eq!(row.identifier().unwrap().as_str(), "new-id");
    assert_eq!(
        deposed_generations(&state),
        vec![(desired.resolved_id(), "old-id".into(), None)],
    );
}

#[test]
fn normal_displaced_depose_at_move_origin_does_not_dedupe_destination() {
    // The normal path keeps main's judgement: an origin depose does not dedupe
    // the destination's displaced depose. upsert_resource drops the origin
    // depose because it matches that row's current instance, so only a depose
    // planned at the destination survives the completed move.
    let source = resource("source", None);
    let desired = resource("target", None);
    let plan = moved_replacement_plan(&source, &desired, true);
    let desired = SavedResolvedResource::from(desired);
    let removals = explicit_removals_for_test(&plan);
    let inputs = ApplyStateSaveInputs::new_for_test(
        vec![desired.clone()],
        plan,
        SchemaRegistry::new(),
        None,
        removals,
    );
    let mut result = ExecutionResult::empty();
    result
        .applied_states
        .insert(desired.id.clone(), complete_create(&desired, "new-id"));
    // This is a checkpoint after the create, before the old delete; no row
    // encoding failure or failed provider operation is injected.
    let state = assemble(
        &inputs,
        prior_state("source", None, "old-id"),
        &carina_core::test_utils::execution_checkpoint(result),
    )
    .expect("ordinary moved replacement writeback must not fail a row");

    assert_eq!(state.resources().len(), 1);
    assert!(state.find_resource_for_id(&source.id).is_none());
    let row = state.find_resource_for_id(&desired.id).unwrap();
    assert_eq!(row.identifier().unwrap().as_str(), "new-id");
    assert_eq!(
        deposed_generations(&state),
        vec![(desired.resolved_id(), "old-id".into(), None)],
    );
}

#[tokio::test]
async fn normal_displaced_stale_absence_errors_before_equal_identifier_skip() {
    // The normal path keeps main's judgement: stale live absence evidence is
    // an error before an equal created identifier can skip the displaced row.
    use crate::commands::shared::managed_refresh::{
        MissingStateRetirements, read_managed_observation,
    };

    let desired = resource("target", None);
    let observed = prior_state("target", None, "observed-id");
    let provider = crate::provider_text_fixtures::boundary(Box::new(
        carina_provider_mock::ConfiguredBuiltinMock::new(
            carina_provider_mock::MockBehavior::default(),
            carina_provider_mock::MockScope::memory(),
        )
        .create_provider()
        .into_inner_for_test(),
    ));
    let target = crate::test_support::refresh_target(
        &desired.id,
        &AppliedIdentifier::new("observed-id").unwrap(),
    );
    let read = read_managed_observation(&provider, &target, Some(&observed))
        .await
        .expect("the live mock read succeeds");
    assert!(read.not_found.is_some());
    let mut missing = MissingStateRetirements::default();
    missing.record(read.not_found);

    let mut plan = Plan::new();
    plan.add(Effect::Create(desired.clone()));
    let removals = explicit_removals_for_test(&plan).with_displaced_missing(missing);
    let inputs = ApplyStateSaveInputs::new_for_test(
        vec![desired.clone()],
        plan,
        SchemaRegistry::new(),
        None,
        removals,
    );
    let mut result = ExecutionResult::empty();
    result
        .applied_states
        .insert(desired.id.clone(), complete_create(&desired, "changed-id"));

    // The live evidence belongs to observed-id; the changed persisted current
    // equals the create result so only the ordering of the checks is tested.
    let error = assemble(
        &inputs,
        prior_state("target", None, "changed-id"),
        &carina_core::test_utils::execution_checkpoint(result),
    )
    .expect_err("stale absence evidence must fail before the identifier equality check");
    assert!(
        matches!(
            &error,
            AppError::Validation(message)
                if message == "Cannot retire mock.test.resource target from state: the persisted current instance changed; create a new plan before applying"
        ),
        "unexpected writeback error: {error:?}",
    );
}
