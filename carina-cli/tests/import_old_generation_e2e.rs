//! Imports must not adopt objects that the same plan will destroy (#4980).

#[path = "common/deposed_object.rs"]
mod common;

use carina_core::effect::UnresolvedSavedEffect as Effect;
use common::*;
use serde_json::json;

const A: &str = "let a = mock.test.resource { name = 'a' }\n";
const N: &str = "let n = mock.test.resource { name = 'a' }\n";
const REPLACEMENT: &str = "let a = mock.test.resource { name = 'a2' }\n";
const READER: &str = "let d = mock.test.resource { name = 'd' comment = a.identifier }\n";
const REMOVE_A: &str = "removed { from = mock.test.resource \"a\" }\n";
const MOVE_A_N: &str = "moved { from = mock.test.resource \"a\" to = mock.test.resource \"n\" }\n";

fn import(target: &str, id: &str) -> String {
    format!("import {{ to = mock.test.resource '{target}' id = '{id}' }}\n")
}

fn old_generation_message(target: &str, id: &str) -> String {
    format!(
        "Error: mock.test.resource.{target}: import id '{id}' is an old generation of mock.test.resource.a that is waiting to be deleted, so it cannot be imported. Delete the `import` block. Applying without it deletes that object once nothing else depends on it. To keep the object, do not apply"
    )
}

fn orphan_message(id: &str) -> String {
    format!(
        "Error: mock.test.resource.n: import id '{id}' is the object of mock.test.resource.a, which this plan deletes because it is no longer in the configuration. To keep the object, replace the `import` block with moved {{ from = mock.test.resource \"a\" to = mock.test.resource \"n\" }}, or keep it and add removed {{ from = mock.test.resource \"a\" }}"
    )
}

fn replacement_message(id: &str) -> String {
    format!(
        "Error: mock.test.resource.n: import id '{id}' is the object of mock.test.resource.a, which this plan deletes to replace it. To keep the object as mock.test.resource.n, delete the `import` block, give the new definition of a another `let` name, and add moved {{ from = mock.test.resource \"a\" to = mock.test.resource \"n\" }}"
    )
}

fn assert_managed(project: &Project, target: &str, id: &str) {
    let state = project.state();
    let managed = row(&state, target);
    assert_eq!(managed["current"]["kind"], "applied", "{state:#}");
    assert_eq!(identifier(managed), id, "{state:#}");
    project.assert_object(id, true);
}

#[test]
fn reader_update_failure_rejects_old_generation_import_from_separate_file() {
    let (project, original) = Project::replacement(UPDATE_FAILURE);
    let x = identifier(&original);
    project.write("main.crn", format!("{REPLACEMENT}{READER}{N}"));
    project.write("rec.crn", import("n", x));
    project.assert_import_rejected(x, &old_generation_message("n", x));
}

#[test]
fn unfinished_create_removed_and_import_rejects_then_cleanup_converges() {
    let (project, original) = Project::replacement(PENDING);
    let x = identifier(&original);
    project.write("main.crn", SHARED);
    project.write("rec.crn", format!("{REMOVE_A}{}", import("n", x)));
    project.assert_import_rejected(x, &old_generation_message("n", x));

    // Follow the printed recovery: delete only the import block.
    project.write("rec.crn", REMOVE_A);
    let (text, plan) = project.save_plan();
    assert!(text.contains("1 to destroy"), "{text}");
    assert_delete(&plan, x, deposed_generation(&project.state()));
    project.clear_operations();
    project.ok(APPLY);
    project.assert_object(x, false);
    assert!(find_row(&project.state(), "a").is_none());
    assert!(
        project
            .writes()
            .iter()
            .any(|op| op == "delete test.resource.a")
    );
    project.assert_converged();
}

#[test]
fn module_child_import_cannot_adopt_an_old_generation() {
    let (project, original) = Project::replacement(UPDATE_FAILURE);
    let x = identifier(&original);
    project.stabilize_dependent();
    project.write(
        "module.crn",
        "let m = use { source = './mod' }\nlet k = m { n = 'a' }\n",
    );
    project.write("mod/arguments.crn", "arguments { n: String }\n");
    project.write("mod/main.crn", "let r = mock.test.resource { name = n }\n");
    project.write("rec.crn", import("k.r", x));
    project.assert_import_rejected(x, &old_generation_message("k.r", x));
}

#[test]
fn deferred_loop_child_import_cannot_adopt_an_old_generation() {
    let (project, original) = Project::replacement(UPDATE_FAILURE);
    let x = identifier(&original);
    project.stabilize_dependent();
    project.write(
        "loop.crn",
        "let producer = mock.test.deferred_source { name = 'producer' }\n\
         let rs = for (_, x) in producer.generated_strings { mock.test.resource { name = x } }\n",
    );
    project.write("rec.crn", import("rs[0]", x));
    project.assert_import_rejected(x, &old_generation_message("rs[0]", x));
}

#[test]
fn anonymous_import_uses_the_address_from_the_plan_and_rejects_old_generation() {
    let (project, original) = Project::replacement(UPDATE_FAILURE);
    let x = identifier(&original);
    project.stabilize_dependent();
    project.write("anonymous.crn", "mock.test.resource { name = 'a' }\n");
    let text = project.ok(&["plan", "."]);
    let target = text
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("+ mock.test.resource ")
                .and_then(|rest| rest.split_whitespace().next())
        })
        .unwrap_or_else(|| panic!("missing anonymous create address:\n{text}"));
    assert!(target.starts_with("mock_test_resource_"), "{text}");
    project.write("rec.crn", import(target, x));
    project.assert_import_rejected(x, &old_generation_message(target, x));
}

#[test]
fn same_address_outcome_unknown_import_cannot_adopt_its_old_generation() {
    let (project, original) = Project::replacement(PENDING);
    let x = identifier(&original);
    let mut state = project.state();
    assert_eq!(row(&state, "a")["current"]["kind"], "create_in_flight");
    let started_at = row(&state, "a")["current"]["started_at"].clone();
    assert!(started_at.is_string());
    row_mut(&mut state, "a")["current"] = json!({
        "kind": "create_outcome_unknown",
        "started_at": started_at
    });
    project.write_state(&state);
    project.write("rec.crn", import("a", x));
    project.assert_import_rejected(x, &old_generation_message("a", x));
}

#[test]
fn orphan_import_is_rejected_and_both_printed_remedies_preserve_the_object() {
    for use_removed in [false, true] {
        let project = Project::applied(A);
        let x = identifier(row(&project.state(), "a")).to_owned();
        project.write("main.crn", N);
        project.write("rec.crn", import("n", &x));
        project.assert_import_rejected(&x, &orphan_message(&x));

        // Use exactly one of the two blocks printed in the error.
        project.write(
            "rec.crn",
            if use_removed {
                format!("{}{REMOVE_A}", import("n", &x))
            } else {
                MOVE_A_N.to_string()
            },
        );
        let text = project.ok(&["plan", "."]);
        assert!(text.contains("0 to destroy"), "{text}");
        assert!(
            text.contains(if use_removed {
                "1 to import"
            } else {
                "1 to move"
            }),
            "{text}"
        );
        project.clear_operations();
        project.ok(APPLY);
        project.assert_no_deletes();
        assert!(project.writes().is_empty(), "{:?}", project.writes());
        assert_managed(&project, "n", &x);
        assert!(find_row(&project.state(), "a").is_none());
        assert_eq!(rows(&project.state()).len(), 1);
        project.assert_converged();
    }
}

#[test]
fn replacement_import_is_rejected_in_both_orders_and_the_printed_move_keeps_it() {
    for with_reader in [false, true] {
        let reader = if with_reader { READER } else { "" };
        let project = Project::applied(&format!("{A}{reader}"));
        let x = identifier(row(&project.state(), "a")).to_owned();
        project.write("main.crn", format!("{REPLACEMENT}{reader}{N}"));
        // The reader requires create before destroy; without it the default
        // replacement is delete before create.
        project.write("rec.crn", import("n", &x));
        project.assert_import_rejected(&x, &replacement_message(&x));

        // Delete the import, rename the new definition of a to b, and move a to n.
        project.write(
            "main.crn",
            format!(
                "let b = mock.test.resource {{ name = 'a2' }}\n{}{}",
                reader.replace("a.identifier", "b.identifier"),
                N,
            ),
        );
        project.write("rec.crn", MOVE_A_N);
        let text = project.ok(&["plan", "."]);
        assert!(
            text.contains("0 to destroy") && text.contains("1 to move"),
            "{text}"
        );
        project.clear_operations();
        project.ok(APPLY);
        project.assert_no_deletes();
        assert_managed(&project, "n", &x);
        let state = project.state();
        assert!(find_row(&state, "a").is_none());
        let b = row(&state, "b");
        assert_ne!(identifier(b), x);
        project.assert_object(identifier(b), true);
        if with_reader {
            assert_eq!(
                row(&state, "d")["current"]["attributes"]["comment"],
                b["current"]["attributes"]["identifier"]
            );
        }
        project.assert_converged();
    }
}

#[test]
fn provider_instance_change_rejects_import_and_the_printed_move_keeps_the_object() {
    const OTHER: &str = "let other = provider mock {}\n";
    let project = Project::applied(&format!("{OTHER}{A}"));
    let x = identifier(row(&project.state(), "a")).to_owned();
    project.write(
        "main.crn",
        format!("{OTHER}let a = mock.test.resource {{ name = 'a' directives {{ provider = other }} }}\n{N}"),
    );
    project.write("rec.crn", import("n", &x));
    project.assert_import_rejected(&x, &replacement_message(&x));

    // Delete the import, rename the new definition of a to b, and move a to n.
    project.write(
        "main.crn",
        format!("{OTHER}let b = mock.test.resource {{ name = 'a' directives {{ provider = other }} }}\n{N}"),
    );
    project.write("rec.crn", MOVE_A_N);
    let text = project.ok(&["plan", "."]);
    assert!(
        text.contains("0 to destroy") && text.contains("1 to move"),
        "{text}"
    );
    project.clear_operations();
    project.ok(APPLY);
    project.assert_no_deletes();
    assert_managed(&project, "n", &x);
    let state = project.state();
    assert!(find_row(&state, "a").is_none());
    let b = row(&state, "b");
    assert_ne!(identifier(b), x);
    project.assert_object(identifier(b), true);
    project.assert_converged();
}

#[test]
fn import_of_an_object_that_stays_managed_still_succeeds() {
    let project = Project::applied(A);
    let x = identifier(row(&project.state(), "a")).to_owned();
    project.write("main.crn", format!("{A}{N}"));
    project.write("rec.crn", import("n", &x));
    let text = project.ok(&["plan", "."]);
    assert!(
        text.contains("1 to import") && text.contains("0 to destroy"),
        "{text}"
    );
    project.clear_operations();
    project.ok(APPLY);
    assert!(project.writes().is_empty(), "{:?}", project.writes());
    assert_managed(&project, "a", &x);
    assert_managed(&project, "n", &x);
    assert_eq!(rows(&project.state()).len(), 2);
    project.assert_converged();
}

#[test]
fn removed_row_can_import_its_current_object_while_deleting_its_old_generation() {
    let (project, original) = Project::replacement(UPDATE_FAILURE);
    let old = identifier(&original);
    let current = identifier(row(&project.state(), "a")).to_owned();
    // Keep d unchanged without reading the resource imported in this apply (#4979).
    project.write(
        "main.crn",
        format!(
            "let n = mock.test.resource {{ name = 'a2' }}\n\
             let d = mock.test.resource {{ name = 'd' comment = '{old}' }}\n"
        ),
    );
    project.write("rec.crn", format!("{REMOVE_A}{}", import("n", &current)));
    let (text, plan) = project.save_plan();
    assert!(
        text.contains("1 to import") && text.contains("1 to destroy"),
        "{text}"
    );
    assert_delete(&plan, old, deposed_generation(&project.state()));
    project.clear_operations();
    project.ok(APPLY);
    assert_managed(&project, "n", &current);
    project.assert_object(old, false);
    assert!(find_row(&project.state(), "a").is_none());
    project.assert_converged();
}

#[test]
fn leftover_import_on_managed_target_stays_a_noop_after_failed_replacement() {
    let project = Project::applied(&format!("{A}{READER}"));
    let old = identifier(row(&project.state(), "a")).to_owned();
    project.write("rec.crn", import("a", &old));
    project.write("main.crn", format!("{REPLACEMENT}{READER}"));
    let failure = project.run(APPLY, UPDATE_FAILURE, false);
    assert!(
        failure.contains("CARINA_MOCK_UPDATE_FAIL_FOR requested update failure"),
        "{failure}"
    );
    let current = identifier(row(&project.state(), "a")).to_owned();
    assert_ne!(current, old);
    assert_eq!(row(&project.state(), "a")["deposed"][0]["identifier"], old);

    let (text, plan) = project.save_plan();
    assert!(
        text.contains("1 to destroy") && !text.contains("1 to import"),
        "{text}"
    );
    assert_eq!(plan.plan.import_identifiers().count(), 0);
    assert_delete(&plan, &old, deposed_generation(&project.state()));
    project.clear_operations();
    project.ok(APPLY);
    project.assert_object(&old, false);
    assert_managed(&project, "a", &current);
    project.assert_converged();
}

#[test]
fn same_identifier_of_another_resource_type_still_plans_delete_and_import() {
    let (project, original) = Project::replacement(UPDATE_FAILURE);
    let x = identifier(&original);
    project.stabilize_dependent();
    project.write(
        "other.crn",
        "let n = mock.test.creation_conflicting { name = 'a' }\n",
    );
    project.write(
        "rec.crn",
        format!("import {{ to = mock.test.creation_conflicting 'n' id = '{x}' }}\n"),
    );
    let before = project.state();
    project.clear_operations();
    let (text, plan) = project.save_plan();
    assert!(
        text.contains("1 to import") && text.contains("1 to destroy"),
        "{text}"
    );
    assert_delete(&plan, x, deposed_generation(&before));
    assert!(
        matches!(plan.plan.effects().iter().find(|effect| matches!(effect, Effect::Import { .. })),
        Some(Effect::Import { id, .. }) if id.resource_type == "test.creation_conflicting")
    );
    assert_eq!(project.state(), before);
    assert!(project.writes().is_empty());
    project.assert_object(x, true);
    // The mock store uses only the identifier as its key; this cross-type
    // collision is a plan control and is deliberately not applied to that store.
}
