//! Deferred-for child takeover (#4575, #4671), removed collisions (#4674),
//! convergence after apply-time expansion (#3563), and unfinished-create recovery (#4947).

use std::collections::BTreeSet;
use std::fs;

use serde_json::Value;

#[path = "support/state_ops.rs"]
mod state_ops;
use state_ops::*;

#[test]
fn protected_source_can_move_to_a_bound_deferred_child() {
    for mode in [ApplyMode::Live, ApplyMode::SavedPlan] {
        let scenario = Scenario::new();
        scenario.write(
            "main.crn",
            "let old = mock.test.resource { name = 'a' directives { prevent_destroy = true } }\n",
        );
        assert_success(
            "seed protected source",
            &scenario.carina(&["apply", ".", "--auto-approve"]),
        );
        let original = identifier(row(&scenario.state(), "old")).to_owned();
        scenario.deferred_loop(LoopShape::Positional);
        scenario.state_op(Operation::Move, "rs[0]", &original);
        let plan = assert_success(
            "plan protected deferred move",
            &scenario.plan(mode, GENERATED_STRINGS),
        );
        assert!(plan.contains("1 to move"), "{plan}");
        assert!(plan.contains("0 to destroy"), "{plan}");
        scenario.clear_operations();
        assert_success(
            "apply protected deferred move",
            &scenario.apply(mode, GENERATED_STRINGS),
        );
        let state = scenario.state();
        assert!(find_row(&state, "old").is_none(), "{state:#}");
        assert_eq!(identifier(row(&state, "rs[0]")), original);
        assert!(scenario.objects().contains_key(&original));
        assert!(
            scenario
                .operations()
                .iter()
                .all(|line| !line.starts_with("delete "))
        );
    }
}

const REMOVED_COLLISION: &str = "removed block from mock.test.resource rs[0] collides with desired resource mock.test.resource rs[0]: applying this plan would both upsert and clean up the same resource id";

fn assert_pending(text: &str, shape: LoopShape) {
    assert_line_ends_with(
        text,
        &format!(
            "+ mock.test.resource {}[*] (N records after producer applies)",
            shape.binding(),
        ),
    );
}

fn assert_no_changes(scenario: &Scenario) {
    let plan = assert_success("second carina plan", &scenario.carina(&["plan", "."]));
    assert_line_ends_with(&plan, "No changes. Infrastructure is up-to-date.");
}

fn assert_serialized_takeover(plan: &Value, operation: Operation, target: &str) {
    assert_eq!(plan["version"], 56);
    let effects = plan["plan"]["effects"].as_array().expect("saved effects");
    assert!(
        effects
            .iter()
            .all(|effect| effect.get("Move").is_none() && effect.get("Import").is_none()),
        "owned operations must not be top-level: {plan:#}"
    );
    let payload = effects
        .iter()
        .find_map(|effect| {
            effect
                .get("DeferredCreate")
                .or_else(|| effect.get("DeferredReplace"))
        })
        .expect("deferred owner");
    let takeovers = payload["takeovers"]
        .as_array()
        .expect("serialized takeovers");
    assert_eq!(takeovers.len(), 1);
    let (variant, id) = match operation {
        Operation::Move => ("Move", "to"),
        Operation::Import => ("Import", "id"),
    };
    assert_eq!(takeovers[0][variant][id]["identity"], target);
}

fn assert_takeover(shape: LoopShape, operation: Operation, mode: ApplyMode) {
    let scenario = Scenario::new();
    let original_identifier = scenario.prepare_object(operation);
    scenario.deferred_loop(shape);
    let target = shape.child(0);
    let sibling = shape.child(1);
    scenario.state_op(operation, &target, &original_identifier);

    let plan = assert_success(
        "plan child takeover",
        &scenario.plan(mode, GENERATED_STRINGS),
    );
    assert_pending(&plan, shape);
    match operation {
        Operation::Move => {
            assert!(plan.contains("1 to move"), "{plan}");
            assert_line_ends_with(
                &plan,
                &format!("-> mock.test.resource {target} (moved from: old)"),
            );
        }
        Operation::Import => {
            assert!(plan.contains("1 to import"), "{plan}");
            assert_line_ends_with(
                &plan,
                &format!("<- mock.test.resource {target} (import: {original_identifier})"),
            );
        }
    }

    let serialized = match mode {
        ApplyMode::SavedPlan => read_json(&scenario.project.join("p.json")),
        ApplyMode::Live => {
            let output = scenario.carina(&["plan", ".", "--json"]);
            assert_success("JSON plan child takeover", &output);
            serde_json::from_slice(&output.stdout).expect("JSON plan document")
        }
    };
    assert_serialized_takeover(&serialized, operation, &target);

    scenario.clear_operations();
    let apply = assert_success(
        "apply child takeover",
        &scenario.apply(mode, GENERATED_STRINGS),
    );
    let operations = scenario.operations();
    assert!(
        !operations.contains(&format!("create test.resource.{target}")),
        "{} must consume {target} instead of creating it again; operations: {operations:?}\n{apply}",
        operation.name(),
    );
    assert!(
        !apply.contains(&format!("Create mock.test.resource {target}")),
        "apply must not report a create for the taken-over child:\n{apply}",
    );

    let state = scenario.state();
    assert_eq!(
        rows(&state).len(),
        3,
        "producer and two children: {state:#}"
    );
    assert_eq!(identifier(row(&state, &target)), original_identifier);
    assert!(find_row(&state, "old").is_none(), "{state:#}");
    assert_eq!(row(&state, &target)["current"]["attributes"]["name"], "a");
    assert_eq!(row(&state, &sibling)["current"]["attributes"]["name"], "b");

    let objects = scenario.objects();
    assert_eq!(objects.len(), 3, "no duplicate or orphan: {objects:#?}");
    let owned = rows(&state).iter().map(identifier).collect::<BTreeSet<_>>();
    assert_eq!(owned, objects.keys().map(String::as_str).collect());
    assert_eq!(
        objects
            .values()
            .filter(|object| object["name"] == "a")
            .count(),
        1,
        "the taken-over object must be the only a: {objects:#?}",
    );

    assert_line_ends_with(&apply, "Apply complete! 3 changes applied.");
    let applied_line = operation.applied_line(&target);
    assert_line_ends_with(&apply, &applied_line);
    let producer = apply
        .find("✓ Create mock.test.deferred_source producer")
        .expect(&apply);
    if let Operation::Import = operation {
        let importing =
            format!("<- Importing mock.test.resource.{target} (id: {original_identifier})...");
        assert_line_ends_with(&apply, &importing);
        assert!(
            producer < apply.find(&importing).expect(&apply),
            "the import must not start before the producer applies:\n{apply}",
        );
    }
    let takeover = apply.find(&applied_line).expect(&apply);
    let sibling_progress = apply
        .lines()
        .find(|line| line.contains(&format!("✓ Create mock.test.resource {sibling}")))
        .expect(&apply);
    assert!(sibling_progress.contains("3/3"), "{apply}");
    let remaining = apply
        .find(&format!("✓ Create mock.test.resource {sibling}"))
        .expect(&apply);
    assert!(
        producer < takeover && takeover < remaining,
        "producer must apply before the takeover, then the remaining child:\n{apply}",
    );
    let creates = operations
        .iter()
        .filter(|line| line.starts_with("create "))
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(
        creates,
        [
            "create test.deferred_source.producer",
            &format!("create test.resource.{sibling}")
        ],
        "only the producer and the remaining child may be created",
    );

    assert_no_changes(&scenario);
}

fn assert_missing_target(shape: LoopShape, operation: Operation, mode: ApplyMode) {
    let scenario = Scenario::new();
    let original_identifier = scenario.prepare_object(operation);
    let old = match operation {
        Operation::Move => Some(row(&scenario.state(), "old").clone()),
        Operation::Import => None,
    };
    scenario.deferred_loop(shape);
    // The positional case loses index 1; the value-keyed case loses key a
    // even though the producer still returns a non-empty list.
    let (target, strings) = match shape {
        LoopShape::Positional | LoopShape::Module => (shape.child(1), r#"["a"]"#),
        LoopShape::ValueKeyed => (shape.child(0), r#"["b"]"#),
    };
    scenario.state_op(operation, &target, &original_identifier);
    let plan = assert_success("plan missing child takeover", &scenario.plan(mode, strings));
    assert_pending(&plan, shape);
    scenario.clear_operations();

    let apply = scenario.apply(mode, strings);
    let text = output_text(&apply);
    let state = scenario.state();
    let sibling = match shape {
        LoopShape::Positional | LoopShape::Module => shape.child(0),
        LoopShape::ValueKeyed => shape.child(1),
    };
    assert!(
        find_row(&state, &sibling).is_some(),
        "successful sibling must be persisted: {state:#}\n{text}"
    );
    assert!(
        scenario
            .operations()
            .contains(&format!("create test.resource.{sibling}")),
        "successful sibling must be created: {:?}\n{text}",
        scenario.operations()
    );
    assert!(
        find_row(&state, &target).is_none(),
        "{} must not be applied to non-existent child {target}; state: {state:#}\n{text}",
        operation.name(),
    );
    if let Some(old) = old {
        assert_eq!(
            row(&state, "old"),
            &old,
            "failed move must preserve its source row"
        );
    } else {
        assert!(
            rows(&state)
                .iter()
                .all(|row| identifier(row) != original_identifier),
            "failed import must not take ownership of the external identifier: {state:#}",
        );
        assert!(
            !scenario
                .operations()
                .contains(&format!("read test.resource.{target}")),
            "an absent target must not even dispatch the import read",
        );
    }
    assert!(
        !apply.status.success(),
        "{} to missing child {target} must fail:\n{text}",
        operation.name(),
    );
    let error = String::from_utf8_lossy(&apply.stderr);
    assert!(
        error.contains(&target) && error.to_ascii_lowercase().contains(operation.name()),
        "error must name the child and unapplied {}:\n{text}",
        operation.name(),
    );
    assert!(
        !text.contains(&operation.applied_line(&target)),
        "missing child takeover must not be reported as applied:\n{text}",
    );
    let objects = scenario.objects();
    assert_eq!(objects[&original_identifier]["name"], "a");
    let mut owned = rows(&state).iter().map(identifier).collect::<BTreeSet<_>>();
    if let Operation::Import = operation {
        owned.insert(&original_identifier);
    }
    assert_eq!(
        owned,
        objects.keys().map(String::as_str).collect(),
        "partial failure must persist every created object without taking over the absent child",
    );
}

fn assert_removed_collision(apply: bool) {
    let scenario = Scenario::new();
    scenario.deferred_loop(LoopShape::Positional);
    assert_success(
        "initial deferred-loop apply",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let state_before =
        fs::read(scenario.project.join("carina.state.json")).expect("state before collision");
    let objects_before = fs::read(&scenario.mock_state).expect("objects before collision");
    scenario.producer("producer2");
    let pending = assert_success(
        "plan producer replacement",
        &scenario.carina(&["plan", "."]),
    );
    assert_pending(&pending, LoopShape::Positional);
    scenario.write(
        "removed.crn",
        "removed { from = mock.test.resource 'rs[0]' }\n",
    );
    scenario.clear_operations();

    let output = if apply {
        scenario.apply(ApplyMode::Live, GENERATED_STRINGS)
    } else {
        scenario.carina(&["plan", "."])
    };
    let text = output_text(&output);
    assert!(
        !output.status.success(),
        "removed collision with a deferred child must be rejected:\n{text}",
    );
    assert!(
        text.contains(REMOVED_COLLISION),
        "expected existing collision wording:\n{text}"
    );
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).expect("state after collision"),
        state_before,
        "collision must leave state byte-for-byte unchanged",
    );
    assert_eq!(
        fs::read(&scenario.mock_state).expect("objects after collision"),
        objects_before
    );
    if apply {
        assert!(
            scenario.operations().iter().all(|line| {
                !line.starts_with("create ")
                    && !line.starts_with("update ")
                    && !line.starts_with("delete ")
            }),
            "live apply must reject the collision before any provider mutation: {:?}",
            scenario.operations(),
        );
    }
}

fn assert_moved_source_collision(original_shape: LoopShape, target: &str, apply: bool) {
    let scenario = Scenario::new();
    scenario.deferred_loop(original_shape);
    assert_success(
        "initial deferred-loop apply",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let source = original_shape.child(0);
    row(&scenario.state(), &source);
    let state_before =
        fs::read(scenario.project.join("carina.state.json")).expect("state before collision");
    let objects_before = fs::read(&scenario.mock_state).expect("objects before collision");
    scenario.deferred_loop(LoopShape::Positional);
    scenario.producer("producer2");
    if target == "keep" {
        scenario.write(
            "keep.crn",
            "let keep = mock.test.resource { name = 'keep' }\n",
        );
    }
    let pending = assert_success(
        "plan producer replacement",
        &scenario.carina(&["plan", "."]),
    );
    assert_pending(&pending, LoopShape::Positional);
    scenario.write(
        "moved.crn",
        &format!(
            "moved {{ from = mock.test.resource '{source}' to = mock.test.resource '{target}' }}\n"
        ),
    );
    scenario.clear_operations();

    let output = if apply {
        scenario.apply(ApplyMode::Live, GENERATED_STRINGS)
    } else {
        scenario.carina(&["plan", "."])
    };
    let text = output_text(&output);
    assert!(
        !output.status.success(),
        "moved source collision with a deferred child must be rejected:\n{text}",
    );
    assert!(
        text.contains(&format!(
            "moved/rename pair from mock.test.resource {source} collides with a desired resource: applying this plan would both upsert and clean up the same resource id"
        )),
        "expected existing collision wording:\n{text}",
    );
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).expect("state after collision"),
        state_before,
        "collision must leave state byte-for-byte unchanged",
    );
    assert_eq!(
        fs::read(&scenario.mock_state).expect("objects after collision"),
        objects_before,
    );
    let operations = scenario.operations();
    assert!(
        operations.iter().all(|line| {
            !line.starts_with("create ")
                && !line.starts_with("update ")
                && !line.starts_with("delete ")
        }),
        "collision must be rejected before any provider mutation: {operations:?}",
    );
}

fn assert_deferred_replan(shape: LoopShape) {
    let scenario = Scenario::new();
    scenario.deferred_loop(shape);
    let plan = assert_success("initial deferred plan", &scenario.carina(&["plan", "."]));
    assert_pending(&plan, shape);
    assert_success(
        "apply deferred loop",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let before = scenario.state();
    assert_eq!(rows(&before).len(), 3);
    row(&before, &shape.child(0));
    row(&before, &shape.child(1));
    assert_eq!(scenario.objects().len(), 3);
    scenario.clear_operations();
    assert_no_changes(&scenario);
    assert_eq!(scenario.state(), before);
    assert!(
        scenario
            .operations()
            .iter()
            .all(|line| !line.starts_with("create ")),
        "a no-op re-plan must not re-create synthesized children",
    );
}

#[test]
fn plan_reads_and_deferred_child_takeovers_remain_separate() {
    for operation in [Operation::Move, Operation::Import] {
        let scenario = Scenario::new();
        let identifier = scenario.prepare_object(operation);
        scenario.deferred_loop(LoopShape::Positional);
        scenario.state_op(operation, "rs[0]", &identifier);
        scenario.write(
            "data.crn",
            "let q = read mock.iam.Roles { name_regex = 'a' }\n",
        );
        let mut seed = read_json(&scenario.mock_state);
        seed["data_sources"] = serde_json::json!({"iam.Roles.q": {"names": ["n1"]}});
        fs::write(&scenario.mock_state, serde_json::to_vec(&seed).unwrap()).unwrap();

        let text = assert_success(
            "plan completed read and child takeover",
            &scenario.carina(&["plan", ".", "--out", "p.json", "--image", "plan.svg"]),
        );
        let (actions, reads) = text
            .split_once("Data sources read during plan:")
            .expect(&text);
        assert_pending(actions, LoopShape::Positional);
        let takeover = match operation {
            Operation::Move => "  -> mock.test.resource rs[0] (moved from: old)".to_string(),
            Operation::Import => {
                format!("  <- mock.test.resource rs[0] (import: {identifier})")
            }
        };
        assert!(
            actions.lines().any(|line| line.trim_end() == takeover),
            "{text}"
        );
        assert!(!actions.contains("<= mock.iam.Roles q"), "{text}");
        assert_line_ends_with(reads, "<= mock.iam.Roles q");
        assert!(reads.contains("n1"), "{text}");
        assert!(!text.contains("to read"), "{text}");
        assert!(
            text.contains(&format!("1 to {}", operation.name())),
            "{text}"
        );
        assert_serialized_takeover(
            &read_json(&scenario.project.join("p.json")),
            operation,
            "rs[0]",
        );

        let image = fs::read_to_string(scenario.project.join("plan.svg")).unwrap();
        let takeover_node = image
            .split("<g>")
            .filter_map(|group| group.split_once("</g>").map(|(node, _)| node))
            .find(|node| node.contains(">rs[0]</text>"))
            .expect("image must contain the takeover's own node");
        match operation {
            Operation::Move => {
                assert!(takeover_node.contains(">move</text>"), "{takeover_node}");
                assert!(
                    takeover_node.contains(">from mock.test.resource.old</text>"),
                    "{takeover_node}"
                );
            }
            Operation::Import => {
                assert!(takeover_node.contains(">import</text>"), "{takeover_node}");
            }
        }
        assert!(image.contains("Data sources read during plan:"), "{image}");
        assert!(image.contains("n1"), "{image}");

        let saved = assert_success(
            "apply saved read and child takeover plan",
            &scenario.apply(ApplyMode::SavedPlan, GENERATED_STRINGS),
        );
        let (actions, reads) = saved
            .split_once("Data sources read during plan:")
            .expect(&saved);
        assert!(
            actions.lines().any(|line| line.trim_end() == takeover),
            "{saved}"
        );
        assert_line_ends_with(reads, "<= mock.iam.Roles q");
        assert!(!saved.contains("to read"), "{saved}");
    }
}

#[test]
fn moved_takes_over_positional_deferred_child() {
    assert_takeover(LoopShape::Positional, Operation::Move, ApplyMode::Live);
}

#[test]
fn import_takes_over_positional_deferred_child() {
    assert_takeover(LoopShape::Positional, Operation::Import, ApplyMode::Live);
}

#[test]
fn moved_takes_over_value_keyed_deferred_child() {
    assert_takeover(LoopShape::ValueKeyed, Operation::Move, ApplyMode::Live);
}

#[test]
fn import_takes_over_value_keyed_deferred_child() {
    assert_takeover(LoopShape::ValueKeyed, Operation::Import, ApplyMode::Live);
}

#[test]
fn moved_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Move, ApplyMode::Live);
}

#[test]
fn import_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Import, ApplyMode::Live);
}

#[test]
fn saved_plan_moved_takes_over_deferred_child() {
    assert_takeover(LoopShape::Positional, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_import_takes_over_deferred_child() {
    assert_takeover(
        LoopShape::Positional,
        Operation::Import,
        ApplyMode::SavedPlan,
    );
}

#[test]
fn saved_plan_moved_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_import_takes_over_module_deferred_child() {
    assert_takeover(LoopShape::Module, Operation::Import, ApplyMode::SavedPlan);
}

#[test]
fn conflicting_move_and_import_are_rejected_before_deferred_child_takeover() {
    let scenario = Scenario::new();
    let moved_identifier = scenario.prepare_object(Operation::Move);
    let imported_identifier = scenario.prepare_object(Operation::Import);
    scenario.deferred_loop(LoopShape::Positional);
    scenario.state_op(Operation::Move, "rs[0]", &moved_identifier);
    scenario.state_op(Operation::Import, "rs[0]", &imported_identifier);
    let state_before = fs::read(scenario.project.join("carina.state.json")).unwrap();
    let objects_before = scenario.objects();
    scenario.clear_operations();
    for args in [
        ["validate", "."].as_slice(),
        ["plan", "."].as_slice(),
        ["apply", ".", "--auto-approve"].as_slice(),
    ] {
        let output = scenario.carina(args);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(
            text.contains("Duplicate")
                && text.contains("rs[0]")
                && text.contains("delete one of the blocks"),
            "{text}"
        );
        assert_eq!(
            fs::read(scenario.project.join("carina.state.json")).unwrap(),
            state_before
        );
        assert_eq!(scenario.objects(), objects_before);
        assert_eq!(identifier(row(&scenario.state(), "old")), moved_identifier);
        assert!(scenario.operations().is_empty());
    }
}

#[test]
fn failed_takeover_import_reports_interpolated_identifier() {
    let scenario = Scenario::new();
    scenario.deferred_loop(LoopShape::Positional);
    scenario.write(
        "import.crn",
        r#"import {
  to = mock.test.resource 'rs[0]'
  id = "${producer.generated_strings[0]}-id"
}
"#,
    );
    let plan = assert_success(
        "plan interpolated child import",
        &scenario.plan(ApplyMode::Live, GENERATED_STRINGS),
    );
    assert_pending(&plan, LoopShape::Positional);
    scenario.clear_operations();

    let apply = scenario.apply(ApplyMode::Live, GENERATED_STRINGS);
    let text = output_text(&apply);
    assert!(!apply.status.success(), "{text}");
    assert_line_ends_with(&text, "<- Importing mock.test.resource.rs[0] (id: a-id)...");
    assert!(
        scenario
            .operations()
            .contains(&"read test.resource.rs[0]".into())
    );
    assert!(
        !scenario
            .operations()
            .contains(&"create test.resource.rs[0]".into())
    );
    let state = scenario.state();
    row(&state, "producer");
    assert!(find_row(&state, "rs[0]").is_none(), "{state:#}");
    assert_eq!(
        rows(&state).iter().map(identifier).collect::<BTreeSet<_>>(),
        scenario.objects().keys().map(String::as_str).collect(),
        "partial failure must persist every created object",
    );
    let failure = text
        .lines()
        .find(|line| line.trim_start().starts_with("✗ Import "))
        .expect(&text);
    assert!(
        failure
            .trim_start()
            .starts_with("✗ Import mock.test.resource rs[0] (id: a-id) took ")
            && !failure.contains("producer.generated_strings"),
        "the failure must use the ordinary import format with the resolved identifier:\n{text}",
    );
}

#[test]
fn saved_plan_import_takes_over_deferred_replacement_child() {
    let scenario = Scenario::new();
    scenario.deferred_loop(LoopShape::Positional);
    assert_success(
        "initial deferred-loop apply",
        &scenario.apply(ApplyMode::Live, GENERATED_STRINGS),
    );
    let imported_identifier = scenario.prepare_external_object("c");
    scenario.producer("producer2");
    scenario.state_op(Operation::Import, "rs[2]", &imported_identifier);
    let strings = r#"["a","b","c"]"#;
    let plan = assert_success(
        "plan deferred replacement takeover",
        &scenario.plan(ApplyMode::SavedPlan, strings),
    );
    assert_pending(&plan, LoopShape::Positional);
    let serialized = read_json(&scenario.project.join("p.json"));
    assert_serialized_takeover(&serialized, Operation::Import, "rs[2]");
    assert!(
        serialized["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect.get("DeferredReplace").is_some()),
        "the existing loop must be deferred for replacement: {serialized:#}",
    );
    scenario.clear_operations();

    let apply = assert_success(
        "apply deferred replacement takeover",
        &scenario.apply(ApplyMode::SavedPlan, strings),
    );
    let operations = scenario.operations();
    assert!(
        !operations.contains(&"create test.resource.rs[2]".into()),
        "{operations:?}\n{apply}"
    );
    assert_line_ends_with(&apply, &Operation::Import.applied_line("rs[2]"));
    let state = scenario.state();
    assert_eq!(rows(&state).len(), 4, "{state:#}");
    assert_eq!(identifier(row(&state, "rs[2]")), imported_identifier);
    assert_eq!(
        row(&state, "producer")["current"]["attributes"]["name"],
        "producer2"
    );
    for (index, name) in ["a", "b", "c"].into_iter().enumerate() {
        assert_eq!(
            row(&state, &format!("rs[{index}]"))["current"]["attributes"]["name"],
            name
        );
    }
    let objects = scenario.objects();
    assert_eq!(objects.len(), 4, "{objects:#?}");
    assert_eq!(
        rows(&state).iter().map(identifier).collect::<BTreeSet<_>>(),
        objects.keys().map(String::as_str).collect()
    );
    assert_no_changes(&scenario);
}

#[test]
fn missing_positional_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::Positional, Operation::Move, ApplyMode::Live);
}

#[test]
fn missing_positional_child_leaves_import_unapplied() {
    assert_missing_target(LoopShape::Positional, Operation::Import, ApplyMode::Live);
}

#[test]
fn missing_module_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Move, ApplyMode::Live);
}

#[test]
fn missing_module_child_leaves_import_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Import, ApplyMode::Live);
}

#[test]
fn saved_plan_missing_module_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_missing_module_child_leaves_import_unapplied() {
    assert_missing_target(LoopShape::Module, Operation::Import, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_missing_value_keyed_child_leaves_move_unapplied() {
    assert_missing_target(LoopShape::ValueKeyed, Operation::Move, ApplyMode::SavedPlan);
}

#[test]
fn saved_plan_missing_value_keyed_child_leaves_import_unapplied() {
    assert_missing_target(
        LoopShape::ValueKeyed,
        Operation::Import,
        ApplyMode::SavedPlan,
    );
}

#[test]
fn removed_deferred_child_collision_is_rejected_by_plan() {
    assert_removed_collision(false);
}

#[test]
fn removed_deferred_child_collision_is_rejected_before_live_apply() {
    assert_removed_collision(true);
}

#[test]
fn moved_deferred_child_source_collision_is_rejected_by_plan() {
    assert_moved_source_collision(LoopShape::Positional, "keep", false);
}

#[test]
fn moved_deferred_child_source_collision_is_rejected_before_live_apply() {
    assert_moved_source_collision(LoopShape::Positional, "keep", true);
}

#[test]
fn moved_value_keyed_to_positional_deferred_child_collision_is_rejected_by_plan() {
    assert_moved_source_collision(LoopShape::ValueKeyed, "rs[0]", false);
}

#[test]
fn positional_deferred_children_are_noop_on_second_plan() {
    assert_deferred_replan(LoopShape::Positional);
}

#[test]
fn value_keyed_deferred_children_are_noop_on_second_plan() {
    assert_deferred_replan(LoopShape::ValueKeyed);
}

#[test]
fn module_deferred_children_are_noop_on_second_plan() {
    assert_deferred_replan(LoopShape::Module);
}

const UNUSABLE_MOVE_SOURCES: [(&str, &str); 3] = [
    (
        "create_in_flight",
        r#"Error: mock.test.resource.old: saved state contains an unfinished create, which cannot be resumed through the `moved` block to mock.test.resource "TO"; to try to resume it: restore the configuration from before the move, without the `moved` block, apply, then make the move again; if it cannot be resumed, or to forget it (the cloud resource may remain): delete the `moved` block and add removed { from = mock.test.resource "old" }, which also deletes any old generation left by an unfinished replacement, and, if the cloud resource that the create requested exists (never use the old generation), import { to = mock.test.resource "TO" id = "…" }"#,
    ),
    (
        "create_outcome_unknown",
        r#"Error: mock.test.resource.old: the create may have reached the cloud or been recorded but never sent; its outcome is unknown, so the `moved` block cannot move it to mock.test.resource "TO"; if it exists: delete the `moved` block and add removed { from = mock.test.resource "old" } and import { to = mock.test.resource "TO" id = "…" }; if it doesn't: carina state forget mock.test.resource old"#,
    ),
    (
        "missing_identifier",
        r#"Error: mock.test.resource.old: saved state has no provider identifier, so the `moved` block cannot move it to mock.test.resource "TO"; delete the `moved` block and add removed { from = mock.test.resource "old" } and import { to = mock.test.resource "TO" id = "…" } with the provider identifier"#,
    ),
];

#[derive(Clone, Copy)]
enum Destination {
    DeferredChild,
    DeferredModuleChild,
    KnownChild,
    Named,
}

const DESTINATIONS: [Destination; 4] = [
    Destination::DeferredChild,
    Destination::DeferredModuleChild,
    Destination::KnownChild,
    Destination::Named,
];

impl Destination {
    fn target(self) -> &'static str {
        match self {
            Self::DeferredChild | Self::KnownChild => "rs[0]",
            Self::DeferredModuleChild => "r.rs[0]",
            Self::Named => "nw",
        }
    }
}

fn move_with_unusable_source(kind: &str, destination: Destination) -> Scenario {
    let scenario = Scenario::new();
    let original_identifier = scenario.prepare_object(Operation::Move);
    let mut state = scenario.state();
    assert_eq!(rows(&state).len(), 1);
    assert_eq!(state["resources"][0]["identity"], "old");
    let current = &mut state["resources"][0]["current"];
    match kind {
        "create_in_flight" => {
            *current = serde_json::json!({
                "kind": "create_in_flight",
                "started_at": "2026-10-23T08:00:00Z",
                "envelope": {
                    "token": "pending",
                    "identifier": "issued-id",
                    "write_only": {},
                    "secrets": {},
                    "issued_names": {}
                }
            });
        }
        "create_outcome_unknown" => {
            *current = serde_json::json!({
                "kind": "create_outcome_unknown",
                "started_at": "2026-10-23T08:00:00Z",
                "issued_names": {}
            });
        }
        "missing_identifier" => {
            current["kind"] = "missing_identifier".into();
            assert!(
                current
                    .as_object_mut()
                    .unwrap()
                    .remove("identifier")
                    .is_some()
            );
        }
        _ => panic!("unsupported source row kind: {kind}"),
    }
    fs::write(
        scenario.project.join("carina.state.json"),
        serde_json::to_vec_pretty(&state).unwrap(),
    )
    .unwrap();
    scenario.deferred_loop(LoopShape::Positional);
    match destination {
        Destination::DeferredChild => {}
        Destination::DeferredModuleChild => scenario.deferred_loop(LoopShape::Module),
        Destination::KnownChild => scenario.write(
            "main.crn",
            "let rs = for (_, x) in ['a', 'b'] { mock.test.resource { name = x } }\n",
        ),
        Destination::Named => {
            scenario.write("main.crn", "let nw = mock.test.resource { name = 'a' }\n")
        }
    }
    scenario.state_op(Operation::Move, destination.target(), &original_identifier);
    scenario.clear_operations();
    scenario
}

fn assert_unusable_move_source_fails(
    scenario: &Scenario,
    kind: &str,
    destination: Destination,
) -> String {
    let expected = UNUSABLE_MOVE_SOURCES
        .iter()
        .find(|(source, _)| *source == kind)
        .expect("expected unusable move source error")
        .1
        .replace("TO", destination.target());
    let state_path = scenario.project.join("carina.state.json");
    let state_before = fs::read(&state_path).unwrap();
    let before: Value = serde_json::from_slice(&state_before).unwrap();
    let objects_before = scenario.objects();
    let mut plan_error = None;
    for args in [
        ["plan", "."].as_slice(),
        ["plan", ".", "--out", "p.json"].as_slice(),
        ["apply", ".", "--auto-approve"].as_slice(),
    ] {
        let output = scenario.carina(args);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {text}");
        assert!(
            !scenario.project.join("p.json").exists(),
            "{args:?}: {text}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let error = stdout
            .lines()
            .chain(stderr.lines())
            .find(|line| *line == expected)
            .unwrap_or_else(|| panic!("{args:?}: expected exact error line {expected:?}:\n{text}"));
        if args == ["plan", "."] {
            plan_error = Some(error.to_owned());
        }
        let state_after = fs::read(&state_path).unwrap();
        if state_after != state_before {
            let after: Value = serde_json::from_slice(&state_after).unwrap();
            assert_eq!(
                rows(&after),
                rows(&before),
                "{args:?}: resource rows changed after failure:\n{text}"
            );
        }
        assert_eq!(scenario.objects(), objects_before, "{args:?}: {text}");
        let operations = scenario.operations();
        assert!(
            operations.iter().all(|line| !line.starts_with("create ")),
            "{args:?}: no objects may be created: {operations:?}\n{text}"
        );
    }
    plan_error.expect("plan error line")
}

fn printed_block<'a>(error: &'a str, prefix: &str) -> &'a str {
    let start = error.find(prefix).expect(error);
    let end = start + error[start..].find('}').expect(error) + 1;
    &error[start..end]
}

#[test]
fn moved_to_deferred_child_rejects_unusable_source_rows_before_creating_objects() {
    for (kind, _) in UNUSABLE_MOVE_SOURCES {
        for destination in [Destination::DeferredChild, Destination::DeferredModuleChild] {
            assert_unusable_move_source_fails(
                &move_with_unusable_source(kind, destination),
                kind,
                destination,
            );
        }
    }
}

#[test]
fn moved_to_known_loop_child_rejects_unusable_sources_and_resumes_in_flight() {
    for destination in [Destination::KnownChild, Destination::Named] {
        for (kind, _) in UNUSABLE_MOVE_SOURCES {
            let scenario = move_with_unusable_source(kind, destination);
            if kind != "create_in_flight" {
                assert_unusable_move_source_fails(&scenario, kind, destination);
                continue;
            }
            assert_success(
                "plan known destination move with in-flight source",
                &scenario.carina(&["plan", "."]),
            );
            assert_success(
                "resume in-flight source at known destination",
                &scenario.carina(&["apply", ".", "--auto-approve"]),
            );
            let state = scenario.state();
            assert!(find_row(&state, "old").is_none(), "{state:#}");
            let resumed = row(&state, destination.target());
            assert_eq!(resumed["current"]["kind"], "applied", "{state:#}");
            assert_eq!(identifier(resumed), "issued-id", "{state:#}");
            assert!(scenario.objects().contains_key("issued-id"));
            let operations = scenario.operations();
            assert!(
                operations
                    .iter()
                    .all(|line| line != &format!("create test.resource.{}", destination.target())),
                "the in-flight source must resume: {operations:?}"
            );
        }
    }
}

#[test]
fn unusable_move_source_printed_import_recovery_preserves_existing_object() {
    for (kind, _) in UNUSABLE_MOVE_SOURCES {
        for destination in DESTINATIONS {
            if kind == "create_in_flight"
                && matches!(destination, Destination::KnownChild | Destination::Named)
            {
                // Statically known destinations take over and resume the in-flight row,
                // so no unusable-move-source error is printed.
                continue;
            }
            let scenario = move_with_unusable_source(kind, destination);
            let objects_before = scenario.objects();
            assert_eq!(objects_before.len(), 1);
            let (original_identifier, original_object) = objects_before.iter().next().unwrap();
            let error = assert_unusable_move_source_fails(&scenario, kind, destination);
            let recovery = ["removed {", "import {"]
                .map(|prefix| printed_block(&error, prefix).replace('…', original_identifier))
                .join("\n");
            fs::remove_file(scenario.project.join("moved.crn")).unwrap();
            scenario.write("recovery.crn", &recovery);
            scenario.clear_operations();

            assert_success(
                "plan printed import recovery",
                &scenario.carina(&["plan", "."]),
            );
            assert_success(
                "apply printed import recovery",
                &scenario.carina(&["apply", ".", "--auto-approve"]),
            );
            let state = scenario.state();
            assert!(find_row(&state, "old").is_none(), "{state:#}");
            assert_eq!(
                identifier(row(&state, destination.target())),
                original_identifier.as_str()
            );
            let objects = scenario.objects();
            assert_eq!(&objects[original_identifier], original_object);
            assert_eq!(
                objects
                    .values()
                    .filter(|object| object["name"] == "a")
                    .count(),
                1,
                "recovery must not duplicate the original object: {objects:#?}"
            );
            let operations = scenario.operations();
            assert!(
                operations.iter().all(|line| {
                    line != &format!("create test.resource.{}", destination.target())
                        && !line.starts_with("delete ")
                }),
                "recovery must preserve the original object: {operations:?}"
            );
            assert_no_changes(&scenario);
        }
    }
}

#[test]
fn unknown_move_source_printed_forget_command_works_with_moved_block_present() {
    for destination in DESTINATIONS {
        let scenario = move_with_unusable_source("create_outcome_unknown", destination);
        let mut provider = read_json(&scenario.mock_state);
        provider["states"] = serde_json::json!({});
        fs::write(&scenario.mock_state, serde_json::to_vec(&provider).unwrap()).unwrap();
        assert!(scenario.objects().is_empty());
        let error =
            assert_unusable_move_source_fails(&scenario, "create_outcome_unknown", destination);
        let mut args = error
            .split_once("carina ")
            .expect(&error)
            .1
            .split_whitespace()
            .collect::<Vec<_>>();
        args.push("--auto-approve");

        assert_success("run printed forget command", &scenario.carina(&args));
        assert!(scenario.project.join("moved.crn").exists());
        assert!(find_row(&scenario.state(), "old").is_none());
        assert!(scenario.objects().is_empty());
        assert_success(
            "plan after printed forget command",
            &scenario.carina(&["plan", "."]),
        );
    }
}

#[test]
fn in_flight_move_source_printed_removed_block_recovers() {
    for destination in [Destination::DeferredChild, Destination::DeferredModuleChild] {
        let scenario = move_with_unusable_source("create_in_flight", destination);
        let error = assert_unusable_move_source_fails(&scenario, "create_in_flight", destination);
        fs::remove_file(scenario.project.join("moved.crn")).unwrap();
        scenario.write("recovery.crn", printed_block(&error, "removed {"));

        assert_success(
            "plan printed in-flight forget recovery",
            &scenario.carina(&["plan", "."]),
        );
        assert_success(
            "apply printed in-flight forget recovery",
            &scenario.carina(&["apply", ".", "--auto-approve"]),
        );
        let state = scenario.state();
        assert!(find_row(&state, "old").is_none(), "{state:#}");
        assert_no_changes(&scenario);
    }
}

#[test]
fn in_flight_move_source_can_resume_before_moving_to_deferred_child() {
    let destination = Destination::DeferredChild;
    let scenario = move_with_unusable_source("create_in_flight", destination);
    assert_unusable_move_source_fails(&scenario, "create_in_flight", destination);
    let moved = fs::read_to_string(scenario.project.join("moved.crn")).unwrap();
    fs::remove_file(scenario.project.join("moved.crn")).unwrap();
    scenario.write("main.crn", "let old = mock.test.resource { name = 'a' }\n");
    fs::remove_file(scenario.project.join("producer.crn")).unwrap();
    assert_success(
        "resume with configuration from before the move",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    scenario.deferred_loop(LoopShape::Positional);
    scenario.write("moved.crn", &moved);
    assert_success(
        "plan deferred child move after resuming",
        &scenario.carina(&["plan", "."]),
    );
    assert_success(
        "apply deferred child move after resuming",
        &scenario.carina(&["apply", ".", "--auto-approve"]),
    );
    let state = scenario.state();
    assert!(find_row(&state, "old").is_none(), "{state:#}");
    assert_eq!(identifier(row(&state, "rs[0]")), "issued-id");
    assert_no_changes(&scenario);
}

const UNRESUMABLE_ORPHAN: &str = "Error: mock.test.resource.a: saved state contains an unfinished create, but the resource is absent from configuration; to try to resume it: restore the resource and apply; if it cannot be resumed, or to forget it (its cloud resource may remain): add a `removed` block, which also deletes any old generation left by an unfinished replacement, check that plan deletes nothing you still need, and apply; to manage the resource again: if you gave it a new name, keep that definition next to the `removed` block, otherwise put the definition back after that apply, without the `removed` block; in both cases, if the cloud resource that the create requested exists, add an `import` block for it, never for the old generation";
const UNRESUMABLE_DESTROY: &str = "Error: mock.test.resource.a: saved state contains an unfinished create, which destroy cannot delete; to try to resume it: run apply, then destroy again; if it cannot be resumed: delete the cloud resource yourself if it exists, add a `removed` block for it (the definition can stay), and run destroy again";
const RECOVERY_RESOURCE: &str = "let a = mock.test.resource { name = 'a' }\n";

fn unresumable_carina(scenario: &Scenario, args: &[&str]) -> std::process::Output {
    scenario.carina_with_modes(args, "success", "unchanged")
}

fn assert_recovery_failure(output: &std::process::Output) -> String {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    text
}

fn assert_exact_recovery_error(output: &std::process::Output, expected: &str) {
    let text = assert_recovery_failure(output);
    assert!(text.lines().any(|line| line == expected), "{text}");
}

fn leave_create_in_flight(scenario: &Scenario, address: &str) -> String {
    let output =
        scenario.carina_with_modes(&["apply", ".", "--auto-approve"], "pending", "unchanged");
    let text = assert_recovery_failure(&output);
    assert_eq!(
        row(&scenario.state(), address)["current"]["kind"],
        "create_in_flight"
    );
    assert!(
        text.contains("unfinished create recorded in state;"),
        "{text}"
    );
    text
}

fn assert_unresumable_no_changes(scenario: &Scenario) {
    let text = assert_success(
        "plan after unfinished-create recovery",
        &unresumable_carina(scenario, &["plan", "."]),
    );
    assert_line_ends_with(&text, "No changes. Infrastructure is up-to-date.");
}

fn assert_unresumable_orphan_recovery(cloud_object_exists: bool) {
    let scenario = Scenario::new();
    scenario.write("main.crn", RECOVERY_RESOURCE);
    leave_create_in_flight(&scenario, "a");
    let pending = row(&scenario.state(), "a")["current"].clone();
    assert_recovery_failure(&unresumable_carina(
        &scenario,
        &["apply", ".", "--auto-approve"],
    ));
    assert_eq!(row(&scenario.state(), "a")["current"], pending);
    let imported = cloud_object_exists.then(|| scenario.prepare_external_object("a"));

    scenario.write("main.crn", "");
    assert_exact_recovery_error(
        &unresumable_carina(&scenario, &["plan", "."]),
        UNRESUMABLE_ORPHAN,
    );
    scenario.write(
        "recovery.crn",
        "removed { from = mock.test.resource 'a' }\n",
    );
    assert_success(
        "forget unresumable orphan",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );
    assert!(rows(&scenario.state()).is_empty());
    if let Some(imported) = &imported {
        assert!(scenario.objects().contains_key(imported));
    }

    scenario.write("main.crn", RECOVERY_RESOURCE);
    scenario.write(
        "recovery.crn",
        &imported.as_ref().map_or_else(String::new, |id| {
            format!("import {{ to = mock.test.resource 'a' id = '{id}' }}\n")
        }),
    );
    scenario.clear_operations();
    assert_success(
        "manage resource after forgetting unresumable orphan",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );
    let state = scenario.state();
    assert_eq!(rows(&state).len(), 1);
    let managed = row(&state, "a");
    assert_eq!(managed["current"]["kind"], "applied");
    let operations = scenario.operations();
    if let Some(imported) = imported {
        assert_eq!(identifier(managed), imported);
        assert!(
            operations.iter().all(|line| !line.starts_with("create ")),
            "{operations:?}"
        );
    } else {
        assert!(
            operations
                .iter()
                .any(|line| line == "create test.resource.a"),
            "{operations:?}"
        );
    }
    assert_eq!(scenario.objects().len(), 1);
    assert!(scenario.objects().contains_key(identifier(managed)));
    assert_unresumable_no_changes(&scenario);
}

#[test]
fn unresumable_create_orphan_recovery_imports_existing_object() {
    assert_unresumable_orphan_recovery(true);
}

#[test]
fn unresumable_create_orphan_recovery_creates_absent_object() {
    assert_unresumable_orphan_recovery(false);
}

#[test]
fn unresumable_create_rename_recovery_needs_only_removed_block() {
    let scenario = Scenario::new();
    scenario.write("main.crn", RECOVERY_RESOURCE);
    let note = leave_create_in_flight(&scenario, "a");
    scenario.write("main.crn", "let n = mock.test.resource { name = 'a' }\n");
    assert_exact_recovery_error(
        &unresumable_carina(&scenario, &["plan", "."]),
        UNRESUMABLE_ORPHAN,
    );
    scenario.write("recovery.crn", printed_block(&note, "removed {"));
    assert_success(
        "recover renamed unfinished create with only a removed block",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );

    let state = scenario.state();
    assert_eq!(rows(&state).len(), 1);
    let managed = row(&state, "n");
    assert_eq!(managed["current"]["kind"], "applied");
    let objects = scenario.objects();
    assert_eq!(objects.len(), 1);
    assert!(objects.contains_key(identifier(managed)));
    assert_unresumable_no_changes(&scenario);
}

#[test]
fn unresumable_create_destroy_recovery_forgets_row() {
    let scenario = Scenario::new();
    scenario.write("main.crn", RECOVERY_RESOURCE);
    leave_create_in_flight(&scenario, "a");
    let before = scenario.state();
    assert_exact_recovery_error(
        &unresumable_carina(&scenario, &["destroy", ".", "--auto-approve"]),
        UNRESUMABLE_DESTROY,
    );
    assert_eq!(rows(&scenario.state()), rows(&before));
    scenario.write(
        "recovery.crn",
        "removed { from = mock.test.resource 'a' }\n",
    );
    assert_success(
        "destroy after forgetting unresumable create",
        &unresumable_carina(&scenario, &["destroy", ".", "--auto-approve"]),
    );
    assert!(rows(&scenario.state()).is_empty());
}

#[test]
fn unresumable_create_destroy_recovery_in_module_deletes_dependent_first() {
    let scenario = Scenario::new();
    scenario.write("mod/arguments.crn", "arguments { v: String }\n");
    scenario.write(
        "mod/main.crn",
        "let a = mock.test.resource { name = v }\nlet d = mock.test.resource { name = 'd' comment = a.identifier }\n",
    );
    let config = "let m = use { source = './mod' }\nlet one = m { v = 'a' }\n";
    scenario.write("main.crn", config);
    assert_success(
        "seed module replacement and dependent",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );
    let old = identifier(row(&scenario.state(), "one.a")).to_owned();
    scenario.write("main.crn", &config.replace("v = 'a'", "v = 'a2'"));
    leave_create_in_flight(&scenario, "one.a");
    let before = scenario.state();
    let deposed = row(&before, "one.a")["deposed"].as_array().unwrap();
    assert_eq!(deposed.len(), 1);
    assert_eq!(deposed[0]["identifier"], old);
    assert_eq!(row(&before, "one.d")["current"]["kind"], "applied");
    assert_eq!(
        row(&before, "one.d")["current"]["attributes"]["comment"],
        "a-id"
    );
    assert_exact_recovery_error(
        &unresumable_carina(&scenario, &["destroy", ".", "--auto-approve"]),
        &UNRESUMABLE_DESTROY.replace("mock.test.resource.a:", "mock.test.resource.one.a:"),
    );
    assert_eq!(rows(&scenario.state()), rows(&before));
    scenario.write(
        "recovery.crn",
        "removed { from = mock.test.resource 'one.a' }\n",
    );
    scenario.clear_operations();
    assert_success(
        "destroy module after forgetting unresumable replacement",
        &unresumable_carina(&scenario, &["destroy", ".", "--auto-approve"]),
    );
    let operations = scenario.operations();
    let deletes: Vec<_> = operations
        .iter()
        .filter(|line| line.starts_with("delete "))
        .map(String::as_str)
        .collect();
    assert_eq!(
        deletes,
        ["delete test.resource.one.d", "delete test.resource.one.a"],
        "{operations:?}"
    );
    assert!(scenario.objects().is_empty());
    assert!(rows(&scenario.state()).is_empty());
}

fn unresumable_replacement() -> (Scenario, String, String) {
    let scenario = Scenario::new();
    let config = "let a = mock.test.resource { name = 'a' }\nlet d = mock.test.resource { name = 'd' comment = a.identifier }\n";
    scenario.write("main.crn", config);
    assert_success(
        "seed replacement and dependent",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );
    let old = identifier(row(&scenario.state(), "a")).to_owned();
    scenario.write("main.crn", &config.replace("name = 'a'", "name = 'a2'"));
    let note = leave_create_in_flight(&scenario, "a");
    let state = scenario.state();
    let deposed = row(&state, "a")["deposed"].as_array().unwrap();
    assert_eq!(deposed.len(), 1);
    assert_eq!(deposed[0]["identifier"], old);
    assert_eq!(row(&state, "d")["current"]["kind"], "applied");
    assert_eq!(row(&state, "d")["current"]["attributes"]["comment"], "a-id");
    assert!(scenario.objects().contains_key(&old));
    (scenario, old, note)
}

fn assert_recovery_preserves_old_generation(
    scenario: &Scenario,
    old: &str,
    output: &std::process::Output,
) -> String {
    let text = assert_recovery_failure(output);
    assert!(scenario.objects().contains_key(old));
    let state = scenario.state();
    assert_eq!(row(&state, "d")["current"]["attributes"]["comment"], "a-id");
    let deposed = row(&state, "a")["deposed"].as_array().unwrap();
    assert_eq!(deposed.len(), 1);
    assert_eq!(deposed[0]["identifier"], old);
    let operations = scenario.operations();
    assert!(
        operations.iter().all(|line| !line.starts_with("delete ")),
        "{operations:?}"
    );
    text
}

fn assert_unresumable_rename_recovery(cloud_object_exists: bool) {
    let (scenario, old, note) = unresumable_replacement();
    let dependent = identifier(row(&scenario.state(), "d")).to_owned();
    let imported = cloud_object_exists.then(|| scenario.prepare_external_object("a2"));
    scenario.write(
        "main.crn",
        "let n = mock.test.resource { name = 'a2' }\nlet d = mock.test.resource { name = 'd' comment = n.identifier }\n",
    );
    // Run the blocks printed by core, filling only the documented placeholders.
    let mut recovery = printed_block(&note, "removed {").to_owned();
    if let Some(id) = &imported {
        recovery.push('\n');
        recovery.push_str(
            &printed_block(&note, "import {")
                .replace("<new address>", "n")
                .replace('…', id),
        );
    }
    scenario.write("recovery.crn", &recovery);
    scenario.clear_operations();
    let first = unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]);
    if let Some(imported) = &imported {
        // Imports currently publish their value after the dependent update's resolution.
        let text = assert_recovery_preserves_old_generation(&scenario, &old, &first);
        assert!(
            text.contains(
                "attribute `comment` references `n.identifier` which has not been published yet"
            ),
            "{text}"
        );
        let state = scenario.state();
        assert_eq!(identifier(row(&state, "n")), imported);
        assert_eq!(row(&state, "n")["current"]["kind"], "applied");
        let operations = scenario.operations();
        assert!(
            operations.iter().all(|line| !line.starts_with("create ")),
            "{operations:?}"
        );
        for _ in 0..2 {
            scenario.clear_operations();
            let output = scenario.carina_with_modes_and_env(
                &["apply", ".", "--auto-approve"],
                "success",
                "unchanged",
                &[("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.d")],
            );
            let text = assert_recovery_preserves_old_generation(&scenario, &old, &output);
            assert!(
                text.contains("CARINA_MOCK_UPDATE_FAIL_FOR requested update failure"),
                "{text}"
            );
        }
        scenario.clear_operations();
        assert_success(
            "retry dependent update after import",
            &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
        );
    } else {
        assert_success("recover renamed unfinished replacement", &first);
    }

    let operations = scenario.operations();
    let position = |expected: &str| {
        operations
            .iter()
            .position(|line| line == expected)
            .unwrap_or_else(|| panic!("missing {expected}: {operations:?}"))
    };
    // Only the deposed generation of a has an identifier that can be deleted.
    assert!(
        position("update test.resource.d") < position("delete test.resource.a"),
        "{operations:?}"
    );
    assert!(
        operations
            .iter()
            .all(|line| line != "delete test.resource.d"),
        "{operations:?}"
    );
    if imported.is_some() {
        assert!(
            operations.iter().all(|line| !line.starts_with("create ")),
            "{operations:?}"
        );
    }
    let state = scenario.state();
    assert!(find_row(&state, "a").is_none(), "{state:#}");
    assert_eq!(row(&state, "n")["current"]["kind"], "applied");
    if let Some(imported) = imported {
        assert_eq!(identifier(row(&state, "n")), imported);
    }
    assert_eq!(identifier(row(&state, "d")), dependent);
    assert_eq!(
        row(&state, "d")["current"]["attributes"]["comment"],
        row(&state, "n")["current"]["attributes"]["identifier"]
    );
    let objects = scenario.objects();
    assert!(!objects.contains_key(&old));
    assert!(objects.contains_key(&dependent));
    assert!(objects.contains_key(identifier(row(&state, "n"))));
    assert_unresumable_no_changes(&scenario);
}

#[test]
fn unresumable_create_rename_recovery_creates_before_deleting_old_generation() {
    assert_unresumable_rename_recovery(false);
}

#[test]
fn unresumable_create_rename_recovery_imports_before_deleting_old_generation() {
    assert_unresumable_rename_recovery(true);
}

#[test]
fn unresumable_create_rename_recovery_preserves_old_generation_when_create_fails() {
    let (scenario, old, note) = unresumable_replacement();
    scenario.write(
        "main.crn",
        "let n = mock.test.resource { name = 'a2' }\nlet d = mock.test.resource { name = 'd' comment = n.identifier }\n",
    );
    scenario.write("recovery.crn", printed_block(&note, "removed {"));
    for _ in 0..2 {
        scenario.clear_operations();
        let output =
            scenario.carina_with_modes(&["apply", ".", "--auto-approve"], "pending", "unchanged");
        assert_recovery_preserves_old_generation(&scenario, &old, &output);
        assert_eq!(
            row(&scenario.state(), "n")["current"]["kind"],
            "create_in_flight"
        );
    }
}

#[test]
fn unresumable_create_rename_recovery_preserves_other_calls_of_same_module() {
    let scenario = Scenario::new();
    scenario.write("mod/arguments.crn", "arguments { v: String }\n");
    let module = "let a = mock.test.resource { name = v }\nlet d = mock.test.resource { name = \"d-${v}\" comment = a.identifier }\n";
    scenario.write("mod/main.crn", module);
    let first_call = "let m = use { source = './mod' }\nlet one = m { v = 'x' }\n";
    scenario.write("main.crn", first_call);
    assert_success(
        "seed first module call",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );
    let before = scenario.state();
    let original = identifier(row(&before, "one.a")).to_owned();
    let dependent = identifier(row(&before, "one.d")).to_owned();

    scenario.write(
        "main.crn",
        &format!("{first_call}let two = m {{ v = 'y' }}\n"),
    );
    let note = leave_create_in_flight(&scenario, "two.a");
    scenario.clear_operations();
    scenario.write(
        "mod/main.crn",
        &module
            .replace("let a =", "let n =")
            .replace("comment = a.identifier", "comment = n.identifier"),
    );
    let removed = printed_block(&note, "removed {");
    assert_eq!(
        removed, r#"removed { from = mock.test.resource "two.a" }"#,
        "{note}"
    );
    scenario.write("recovery.crn", removed);

    let plan = assert_success(
        "plan recovery before preserving the other module call",
        &unresumable_carina(&scenario, &["plan", "."]),
    );
    assert_line_ends_with(&plan, "- mock.test.resource one.a");
    let moved = printed_block(&plan, "moved {");
    assert!(
        moved.contains("from = mock.test.resource 'one.a'")
            && moved.contains("to   = mock.test.resource 'one.n'"),
        "{plan}"
    );
    scenario.write("moved.crn", moved);
    let plan = assert_success(
        "plan recovery preserving the other module call",
        &unresumable_carina(&scenario, &["plan", "."]),
    );
    assert!(plan.contains("0 to destroy"), "{plan}");
    assert_success(
        "apply recovery preserving the other module call",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );

    let state = scenario.state();
    assert_eq!(rows(&state).len(), 4);
    assert!(find_row(&state, "one.a").is_none(), "{state:#}");
    assert!(find_row(&state, "two.a").is_none(), "{state:#}");
    assert_eq!(identifier(row(&state, "one.n")), original);
    assert_eq!(identifier(row(&state, "one.d")), dependent);
    for call in ["one", "two"] {
        assert_eq!(
            row(&state, &format!("{call}.d"))["current"]["attributes"]["comment"],
            row(&state, &format!("{call}.n"))["current"]["attributes"]["identifier"]
        );
    }
    let operations = scenario.operations();
    assert!(
        operations.iter().all(|line| !line.starts_with("delete ")),
        "{operations:?}"
    );
    assert_unresumable_no_changes(&scenario);
}

#[test]
fn unresumable_create_orphan_recovery_deletes_old_replacement_generation() {
    let (scenario, old, note) = unresumable_replacement();
    let state = scenario.state();
    let dependent = identifier(row(&state, "d")).to_owned();
    let comment = row(&state, "d")["current"]["attributes"]["comment"]
        .as_str()
        .expect("dependent comment");
    scenario.write(
        "main.crn",
        &format!("let d = mock.test.resource {{ name = 'd' comment = '{comment}' }}\n"),
    );
    assert_exact_recovery_error(
        &unresumable_carina(&scenario, &["plan", "."]),
        UNRESUMABLE_ORPHAN,
    );
    scenario.write("recovery.crn", printed_block(&note, "removed {"));
    scenario.clear_operations();
    assert_success(
        "forget orphan and delete its old generation",
        &unresumable_carina(&scenario, &["apply", ".", "--auto-approve"]),
    );
    let state = scenario.state();
    assert!(find_row(&state, "a").is_none(), "{state:#}");
    assert_eq!(identifier(row(&state, "d")), dependent);
    let operations = scenario.operations();
    assert!(
        operations
            .iter()
            .any(|line| line == "delete test.resource.a"),
        "{operations:?}"
    );
    assert!(
        operations
            .iter()
            .all(|line| line != "delete test.resource.d"),
        "{operations:?}"
    );
    assert!(!scenario.objects().contains_key(&old));
    assert!(scenario.objects().contains_key(&dependent));
    assert_unresumable_no_changes(&scenario);
}
