//! A deposed generation shared with a current row is forgotten, never deleted (#4980).

#[path = "common/deposed_object.rs"]
mod common;

use carina_core::effect::EffectGeneration;
use common::*;
use serde_json::json;

#[test]
fn a_live_plan_and_apply_forget_shared_old_generation() {
    let (project, x) = Project::shared();
    let before = project.state();
    let text = project.ok(&["plan", "."]);
    assert_forget_plan(&text, &before, &x, 1);
    assert_eq!(project.state(), before, "plan must not change state");

    project.clear_operations();
    project.ok(APPLY);
    project.assert_kept(&x);
    project.assert_converged();
}

#[test]
fn b_removed_old_row_forgets_shared_generation_without_deleting() {
    let (project, x) = Project::shared();
    project.write("rec.crn", "removed { from = mock.test.resource 'a' }\n");
    let text = project.ok(&["plan", "."]);
    assert_forget_plan(&text, &project.state(), &x, 1);
    project.clear_operations();
    project.ok(APPLY);
    project.assert_kept(&x);
    project.assert_converged();
}

#[test]
fn c_prevent_destroy_on_current_owner_allows_forgetting_shared_generation() {
    let (project, x) = Project::shared();
    project.write(
        "main.crn",
        SHARED.replace(
            "name = 'a'",
            "name = 'a' directives { prevent_destroy = true }",
        ),
    );
    let text = project.ok(&["plan", "."]);
    assert_forget_plan(&text, &project.state(), &x, 1);
    project.clear_operations();
    project.ok(APPLY);
    project.assert_kept(&x);
}

#[test]
fn d_destroy_deletes_shared_object_exactly_once_through_current_owner() {
    let (project, x) = Project::shared();
    let d = identifier(row(&project.state(), "d")).to_owned();
    project.clear_operations();
    project.ok(&["destroy", ".", "--auto-approve"]);
    let mut writes = project.writes();
    writes.sort();
    assert_eq!(writes, ["delete test.resource.d", "delete test.resource.n"]);
    project.assert_object(&x, false);
    project.assert_object(&d, false);
    assert!(rows(&project.state()).is_empty());
}

#[test]
fn e_saved_plan_forgets_shared_old_generation() {
    let (project, x) = Project::shared();
    let (text, plan) = project.save_plan();
    assert_forget_plan(&text, &project.state(), &x, 1);
    assert_no_saved_deletes(&plan);
    project.clear_operations();
    project.ok(APPLY_PLAN);
    project.assert_kept(&x);
    project.assert_converged();
}

#[test]
fn f_removing_both_rows_keeps_shared_object() {
    let (project, x) = Project::shared();
    project.write(
        "main.crn",
        "let d = mock.test.resource { name = 'd' comment = 'x' }\n",
    );
    project.write(
        "rec.crn",
        "removed { from = mock.test.resource 'n' }\n\
        removed { from = mock.test.resource 'a' }\n",
    );
    let text = project.ok(&["plan", "."]);
    assert_forget_plan(&text, &project.state(), &x, 2);
    project.clear_operations();
    project.ok(APPLY);
    project.assert_no_deletes();
    project.assert_object(&x, true);
    let state = project.state();
    assert_eq!(rows(&state).len(), 1, "{state:#}");
    assert_eq!(row(&state, "d")["current"]["attributes"]["comment"], "x");
    assert!(find_row(&state, "a").is_none() && find_row(&state, "n").is_none());
    project.assert_converged();
}

#[test]
fn g_stale_saved_deposed_delete_rejects_new_current_owner_before_writes() {
    let (project, original) = Project::replacement(UPDATE_FAILURE);
    let x = identifier(&original);
    project.stabilize_dependent();
    let (text, plan) = project.save_plan();
    assert!(
        text.contains(&format!("a (deposed {x})")) && text.contains("1 to destroy"),
        "{text}"
    );
    assert!(
        text.contains("0 to change"),
        "d must not mask the ownership check with drift:\n{text}"
    );
    let mut state = project.state();
    assert_delete(&plan, x, deposed_generation(&state));

    // Deliberately retain serial and lineage: inspect the locked rows themselves.
    row_mut(&mut state, "a")["deposed"] = json!([]);
    state["resources"]
        .as_array_mut()
        .unwrap()
        .push(rebound(&original, "n"));
    project.write_state(&state);
    project.assert_stale_plan_rejected(x);
}

#[test]
fn h_stale_saved_current_delete_rejects_live_import_into_new_owner() {
    let project = Project::applied(
        "let a = mock.test.resource { name = 'a' }\n\
        let z = mock.test.resource { name = 'z' }\n",
    );
    let x = identifier(row(&project.state(), "a")).to_owned();
    project.write("main.crn", "let z = mock.test.resource { name = 'z' }\n");
    let (text, plan) = project.save_plan();
    assert!(
        text.contains("- mock.test.resource a") && text.contains("1 to destroy"),
        "{text}"
    );
    assert_delete(&plan, &x, EffectGeneration::Current);

    project.write(
        "main.crn",
        "let n = mock.test.resource { name = 'a' }\n\
        let z = mock.test.resource { name = 'z' }\n",
    );
    project.write(
        "rec.crn",
        format!(
            "removed {{ from = mock.test.resource 'a' }}\n\
        import {{ to = mock.test.resource 'n' id = '{x}' }}\n"
        ),
    );
    project.clear_operations();
    project.ok(APPLY);
    project.assert_no_deletes();
    project.assert_object(&x, true);
    let state = project.state();
    assert!(find_row(&state, "a").is_none());
    assert_eq!(identifier(row(&state, "n")), x);
    assert_eq!(rows(&state).len(), 2);
    project.assert_stale_plan_rejected(&x);
}

#[test]
fn i_stale_saved_forget_preserves_last_record_when_current_owner_is_gone() {
    let (project, x) = Project::shared();
    let (text, plan) = project.save_plan();
    assert_forget_plan(&text, &project.state(), &x, 1);
    assert_no_saved_deletes(&plan);
    let mut state = project.state();
    state["resources"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["identity"] != "n");
    project.write_state(&state);
    project.assert_stale_plan_rejected(&x);
    let state = project.state();
    assert_eq!(row(&state, "a")["current"], json!({ "kind": "none" }));
    assert_eq!(row(&state, "a")["deposed"][0]["identifier"], x);
}

#[test]
fn j_unowned_old_generation_is_deleted_and_other_resource_type_is_not_an_owner() {
    for saved in [false, true] {
        let (project, original) = Project::replacement(UPDATE_FAILURE);
        let x = identifier(&original);
        project.stabilize_dependent();
        let before = project.state();
        let y = identifier(row(&before, "a"));
        let text = if saved {
            let (text, plan) = project.save_plan();
            assert_delete(&plan, x, deposed_generation(&before));
            text
        } else {
            project.ok(&["plan", "."])
        };
        assert!(
            text.contains(&format!("a (deposed {x})")) && text.contains("1 to destroy"),
            "saved={saved}: {text}"
        );
        project.clear_operations();
        project.ok(if saved { APPLY_PLAN } else { APPLY });
        assert_eq!(
            project.writes(),
            ["delete test.resource.a"],
            "saved={saved}"
        );
        project.assert_object(x, false);
        project.assert_object(y, true);
        let state = project.state();
        assert_eq!(rows(&state).len(), 2);
        assert_eq!(identifier(row(&state, "a")), y);
        assert!(
            row(&state, "a")["deposed"]
                .as_array()
                .is_none_or(Vec::is_empty)
        );
        project.assert_converged();
    }

    // The mock store is keyed only by identifier, so check the plan without
    // applying this cross-type collision to the same mock store entry.
    let (project, x) = Project::shared();
    let mut state = project.state();
    row_mut(&mut state, "n")["resource_type"] = json!("test.creation_conflicting");
    project.write_state(&state);
    // This type has no DSL `identifier` output; retain d's observed comment.
    project.write(
        "main.crn",
        format!(
            "let n = mock.test.creation_conflicting {{ name = 'a' }}\n\
             let d = mock.test.resource {{ name = 'd' comment = {} }}\n",
            row(&state, "d")["current"]["attributes"]["comment"]
        ),
    );
    let (text, plan) = project.save_plan();
    assert_delete(&plan, &x, deposed_generation(&state));
    assert!(
        text.contains(&format!("a (deposed {x})")) && text.contains("1 to destroy"),
        "{text}"
    );
    project.assert_no_deletes();
    project.assert_object(&x, true);
}

#[test]
fn k_stale_saved_current_delete_rejects_live_replacement_of_its_own_row() {
    let project = Project::applied(
        "let a = mock.test.resource { name = 'a' }\n\
        let z = mock.test.resource { name = 'z' }\n",
    );
    let x = identifier(row(&project.state(), "a")).to_owned();
    project.write("main.crn", "let z = mock.test.resource { name = 'z' }\n");
    let (_, plan) = project.save_plan();
    assert_delete(&plan, &x, EffectGeneration::Current);

    project.write(
        "main.crn",
        "let a = mock.test.resource { name = 'a2' }\n\
        let z = mock.test.resource { name = 'z' }\n",
    );
    project.ok(APPLY);
    let y = identifier(row(&project.state(), "a")).to_owned();
    assert_ne!(x, y);
    project.assert_object(&x, false);
    project.assert_object(&y, true);

    let text = project.assert_stale_plan_rejected(&y);
    for expected in ["mock.test.resource.a", &x, &y] {
        assert!(text.contains(expected), "{text}");
    }
    assert!(
        project.operations().is_empty(),
        "must reject before any provider call: {:?}\n{text}",
        project.operations()
    );
    assert_eq!(identifier(row(&project.state(), "a")), y);
}

#[test]
fn l_apply_forgets_last_old_generation_and_prunes_row_with_address_metadata() {
    for saved in [false, true] {
        let (project, x) = Project::shared_with_address_metadata();
        if saved {
            let (_, plan) = project.save_plan();
            assert_no_saved_deletes(&plan);
        }
        project.clear_operations();
        project.ok(if saved { APPLY_PLAN } else { APPLY });
        project.assert_kept(&x);
        project.assert_converged();
    }
}

#[test]
fn m_destroy_forgets_last_old_generation_and_prunes_row_with_address_metadata() {
    let (project, x) = Project::shared_with_address_metadata();
    let d = identifier(row(&project.state(), "d")).to_owned();
    project.clear_operations();
    project.ok(&["destroy", ".", "--auto-approve"]);
    let mut writes = project.writes();
    writes.sort();
    assert_eq!(writes, ["delete test.resource.d", "delete test.resource.n"]);
    project.assert_object(&x, false);
    project.assert_object(&d, false);
    assert!(rows(&project.state()).is_empty());
}

#[test]
fn n_apply_deletes_last_unowned_old_generation_and_prunes_row_with_address_metadata() {
    for saved in [false, true] {
        let (project, x) = Project::shared_with_address_metadata();
        let mut state = project.state();
        state["resources"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["identity"] != "n");
        project.write_state(&state);
        project.write(
            "main.crn",
            format!(
                "let d = mock.test.resource {{ name = 'd' comment = {} }}\n",
                row(&state, "d")["current"]["attributes"]["comment"]
            ),
        );
        if saved {
            let (_, plan) = project.save_plan();
            assert_delete(&plan, &x, deposed_generation(&state));
        }
        project.clear_operations();
        project.ok(if saved { APPLY_PLAN } else { APPLY });
        assert_eq!(project.writes(), ["delete test.resource.a"]);
        project.assert_object(&x, false);
        let state = project.state();
        assert!(find_row(&state, "a").is_none(), "{state:#}");
        assert_eq!(rows(&state).len(), 1, "{state:#}");
        project.assert_converged();
    }
}

#[test]
fn o_destroy_summary_counts_removed_rows_and_standalone_forgotten_generations() {
    for (remove_old, remove_owner) in [(true, false), (false, true), (true, true)] {
        let (project, x) = Project::shared_with_address_metadata();
        project.write(
            "main.crn",
            "let d = mock.test.resource { name = 'd' comment = 'x' }\n",
        );
        let mut removed = String::new();
        if remove_old {
            removed.push_str("removed { from = mock.test.resource 'a' }\n");
        }
        if remove_owner {
            removed.push_str("removed { from = mock.test.resource 'n' }\n");
        }
        project.write("rec.crn", removed);
        project.clear_operations();
        let text = project.ok(&["destroy", ".", "--auto-approve"]);
        let destroyed_count = if remove_owner { 1 } else { 2 };
        let removed_count = if remove_owner { 2 } else { 1 };
        assert!(
            text.contains(&format!(
                "Plan: {destroyed_count} to destroy, {removed_count} to remove from state."
            )),
            "remove_old={remove_old}, remove_owner={remove_owner}: {text}"
        );
        assert!(
            text.contains(&format!(
                "Destroy complete! {destroyed_count} resources destroyed, {removed_count} removed from state."
            )),
            "remove_old={remove_old}, remove_owner={remove_owner}: {text}"
        );
        let mut writes = project.writes();
        writes.sort();
        let expected = if remove_owner {
            vec!["delete test.resource.d"]
        } else {
            vec!["delete test.resource.d", "delete test.resource.n"]
        };
        assert_eq!(writes, expected, "{text}");
        project.assert_object(&x, remove_owner);
        assert!(rows(&project.state()).is_empty());
    }
}

#[test]
fn p_destroy_deletes_last_unowned_old_generation_and_prunes_row_with_address_metadata() {
    let (project, x) = Project::shared_with_address_metadata();
    let mut state = project.state();
    state["resources"]
        .as_array_mut()
        .unwrap()
        .retain(|row| row["identity"] != "n");
    project.write_state(&state);
    project.write(
        "main.crn",
        "let d = mock.test.resource { name = 'd' comment = 'x' }\n",
    );
    project.clear_operations();
    let text = project.ok(&["destroy", ".", "--auto-approve"]);
    let mut writes = project.writes();
    writes.sort();
    assert_eq!(
        writes,
        ["delete test.resource.a", "delete test.resource.d"],
        "{text}"
    );
    project.assert_object(&x, false);
    assert!(rows(&project.state()).is_empty());
}

fn assert_unrecorded_z_delete(text: &str, identifier: &str) {
    for expected in [
        "Saved plan objects changed. Nothing was changed.",
        "State no longer records identifier",
        "as the current object of mock.test.resource.z",
        "carina plan",
    ] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    for expected in ["mock.test.resource.z", identifier] {
        assert_eq!(text.matches(expected).count(), 1, "{text}");
    }
}

#[test]
fn q_stale_saved_current_delete_rejects_an_object_removed_from_state() {
    let project = Project::applied("let z = mock.test.resource { name = 'z' }\n");
    let x = identifier(row(&project.state(), "z")).to_owned();
    project.write("main.crn", "");
    let (text, _) = project.save_plan();
    assert!(
        text.contains("- mock.test.resource z") && text.contains("1 to destroy"),
        "{text}"
    );

    project.write("rec.crn", "removed { from = mock.test.resource 'z' }\n");
    project.clear_operations();
    project.ok(APPLY);
    project.assert_no_deletes();
    project.assert_object(&x, true);
    assert!(find_row(&project.state(), "z").is_none());

    let text = project.assert_stale_plan_rejected(&x);
    assert_unrecorded_z_delete(&text, &x);
}

#[test]
fn r_partly_applied_saved_delete_requires_a_new_plan_before_retry() {
    let project = Project::applied(
        "let a = mock.test.resource { name = 'a' }\n\
         let z = mock.test.resource { name = 'z' }\n",
    );
    let state = project.state();
    let a = identifier(row(&state, "a")).to_owned();
    let z = identifier(row(&state, "z")).to_owned();
    project.write(
        "main.crn",
        "let a = mock.test.resource { name = 'a' }\n\
         let q = mock.test.resource { name = 'q' }\n",
    );
    let (text, _) = project.save_plan();
    assert!(
        text.contains("1 to add") && text.contains("1 to destroy"),
        "{text}"
    );
    project.clear_operations();
    let text = project.run(
        APPLY_PLAN,
        &[("CARINA_MOCK_CREATE_FAIL_FOR", "test.resource.q")],
        false,
    );
    assert!(
        text.contains("CARINA_MOCK_CREATE_FAIL_FOR requested create failure for test.resource.q"),
        "{text}"
    );
    assert!(
        project
            .writes()
            .iter()
            .any(|op| op == "delete test.resource.z"),
        "{text}"
    );
    project.assert_object(&z, false);
    project.assert_object(&a, true);
    assert!(find_row(&project.state(), "z").is_none());

    let text = project.assert_stale_plan_rejected(&a);
    assert_unrecorded_z_delete(&text, &z);

    project.save_plan();
    project.clear_operations();
    project.ok(APPLY_PLAN);
    assert_eq!(project.writes(), ["create test.resource.q"]);
    let state = project.state();
    assert_eq!(identifier(row(&state, "a")), a);
    assert_eq!(rows(&state).len(), 2, "{state:#}");
    assert!(find_row(&state, "z").is_none());
    project.assert_object(&a, true);
    project.assert_object(identifier(row(&state, "q")), true);
    project.assert_object(&z, false);
    project.assert_converged();
}

#[test]
fn s_stale_saved_replacement_rejects_an_object_removed_from_state() {
    let project = Project::applied("let z = mock.test.resource { name = 'z' }\n");
    let x = identifier(row(&project.state(), "z")).to_owned();
    let replacement = "let z = mock.test.resource { name = 'z2' }\n";
    project.write("main.crn", replacement);
    let (_, plan) = project.save_plan();
    assert_eq!(plan.plan.replacement_intents().count(), 1);

    project.write("main.crn", "");
    project.write("rec.crn", "removed { from = mock.test.resource 'z' }\n");
    project.clear_operations();
    project.ok(APPLY);
    project.assert_no_deletes();
    project.assert_object(&x, true);
    assert!(find_row(&project.state(), "z").is_none());
    project.write("main.crn", replacement);
    project.write("rec.crn", "");

    let text = project.assert_stale_plan_rejected(&x);
    assert_unrecorded_z_delete(&text, &x);
}
