use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

use serde_json::Value;
use tempfile::TempDir;

#[path = "support/mock_state.rs"]
mod mock_state;

const REMOVED: &str = "Removed mock.test.resource r from state: resource no longer exists";
const DEFAULT_PROTECTED_REMOVED: &str =
    "Removed mock.test.default_prevent_destroy r from state: resource no longer exists";

struct Scenario {
    project: TempDir,
}

impl Scenario {
    fn new(fixture: &str) -> Self {
        let scenario = Self {
            project: tempfile::tempdir().unwrap(),
        };
        scenario.configure(fixture);
        scenario.success(&["init", "."]);
        scenario.success(&["apply", "--auto-approve", "."]);
        scenario
    }

    fn configure(&self, fixture: &str) {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/missing_resource_state")
            .join(fixture);
        for file in ["backend.crn", "providers.crn", "main.crn"] {
            fs::copy(source.join(file), self.project.path().join(file)).unwrap();
        }
    }

    fn run(&self, args: &[&str], controls: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.project.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.path().join("mock-state.json"),
            )
            .env(
                "CARINA_MOCK_DELETE_LOG",
                self.project.path().join("deletes.log"),
            )
            .envs(controls.iter().copied())
            .args(args)
            .output()
            .expect("run carina")
    }

    fn success(&self, args: &[&str]) -> String {
        let output = self.run(args, &[]);
        assert!(output.status.success(), "{args:?}: {}", text(&output));
        text(&output)
    }

    fn state_bytes(&self) -> Vec<u8> {
        fs::read(self.project.path().join("carina.state.json")).unwrap()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&self.state_bytes()).unwrap()
    }

    fn remove_object(&self, identity: &str) -> (String, Value) {
        let identifier = mock_state::identifier(self.project.path(), identity);
        let file = self.project.path().join("mock-state.json");
        let mut state: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        let object = state["states"]
            .as_object_mut()
            .unwrap()
            .remove(&identifier)
            .unwrap();
        fs::write(file, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        (identifier, object)
    }

    fn assert_retired(&self) {
        assert!(
            self.state()["resources"].as_array().unwrap().is_empty(),
            "missing resource state row must be retired: {}",
            self.state()
        );
    }

    fn assert_no_delete(&self) {
        assert!(
            !self.project.path().join("deletes.log").exists(),
            "state-only retirement must not call provider delete"
        );
    }

    fn saved_orphan(&self) {
        self.remove_object("r");
        self.configure("orphan");
        self.success(&["plan", "--out", "missing.plan.json", "."]);
    }

    fn depose_current(&self) -> Value {
        let mut state = self.state();
        let row = &mut state["resources"][0];
        row["deposed"] = serde_json::json!([{
            "key": "00000000-0000-4000-8000-000000000001",
            "identifier": row["current"]["identifier"],
            "attributes": row["current"]["attributes"],
            "dependency_bindings": [],
        }]);
        row["current"] = serde_json::json!({"kind": "none"});
        let deposed = row["deposed"].clone();
        fs::write(
            self.project.path().join("carina.state.json"),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
        deposed
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn destroy_retires_only_absent_current_row() {
    for orphan in [false, true] {
        let s = Scenario::new("single");
        let serial = s.state()["serial"].as_u64().unwrap();
        s.remove_object("r");
        if orphan {
            s.configure("orphan");
        }
        let output = s.success(&["destroy", "--auto-approve", "."]);
        assert!(
            output.contains(REMOVED),
            "destroy must explain retirement: {output}"
        );
        s.assert_retired();
        assert!(s.state()["serial"].as_u64().unwrap() > serial);
        s.assert_no_delete();
    }
}

#[test]
fn destroy_missing_row_summary_reports_retirements() {
    let s = Scenario::new("single");
    s.remove_object("r");
    let output = s.success(&["destroy", "--auto-approve", "."]);
    println!("Plain retired row:\n{output}");
    assert!(
        output.contains("Plan: 0 to destroy, 1 to remove from state.\n"),
        "destroy plan must count state removals: {output}"
    );
    assert!(
        output.contains("\n\n  mock.test.resource r: resource no longer exists\n"),
        "removal reasons must follow a blank line: {output}"
    );
    assert!(
        output.contains("Destroy complete! 0 resources destroyed, 1 removed from state.\n"),
        "destroy completion must count state removals: {output}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn destroy_explicit_only_removed_output_counts_the_removed_row() {
    let s = Scenario::new("single");
    s.configure("orphan");
    fs::write(
        s.project.path().join("main.crn"),
        "removed { from = mock.test.resource 'r' }\n",
    )
    .unwrap();
    let output = s.run(
        &["destroy", "--auto-approve", "."],
        &[("CARINA_MOCK_READ_FAIL_FOR", "*")],
    );
    let rendered = text(&output);
    assert!(output.status.success(), "{rendered}");
    assert_eq!(
        rendered,
        format!(
            concat!(
                "Acquiring state lock...\n  ✓ Lock acquired\nUsing mock provider\n",
                "Refreshing state...\n\nDestroy Plan:\n\n",
                "  ~ mock.test.resource r (remove from state)\n\n",
                "Plan: 0 to destroy, 1 to remove from state.\n\nRemoved 1 resource(s) from state.\n\n",
                "Saving state...\n  ✓ State saved (serial: {})\n\n",
                "Destroy complete! 0 resources destroyed, 1 removed from state.\n  ✓ Lock released\n",
            ),
            s.state()["serial"],
        ),
        "explicit-only destroy must count its displayed removal: {rendered}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn destroy_retires_absent_prevent_destroy_row_without_force() {
    let s = Scenario::new("protected");
    s.remove_object("r");
    let output = s.success(&["destroy", "--auto-approve", "."]);
    println!("Protected retired row:\n{output}");
    assert!(
        output.contains(&format!(
            "{REMOVED} (prevent_destroy row; nothing was deleted)\n"
        )),
        "destroy must identify the protected row: {output}"
    );
    assert!(
        output.contains("Plan: 0 to destroy, 1 to remove from state.\n")
            && output.contains("Destroy complete! 0 resources destroyed, 1 removed from state.\n"),
        "protected row retirement must be counted: {output}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn destroy_retires_absent_orphan_with_persisted_prevent_destroy_note() {
    let s = Scenario::new("protected");
    s.remove_object("r");
    s.configure("orphan");
    assert_eq!(
        s.state()["resources"][0]["directives"]["prevent_destroy"],
        serde_json::json!({ "kind": "explicit", "value": true }),
    );
    let output = s.success(&["destroy", "--auto-approve", "."]);
    assert!(
        output.contains(&format!(
            "{REMOVED} (prevent_destroy row; nothing was deleted)\n"
        )),
        "destroy must identify the persisted protection: {output}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn apply_retires_absent_orphan_with_persisted_prevent_destroy_note() {
    for saved in [false, true] {
        let s = Scenario::new("protected");
        s.remove_object("r");
        s.configure("orphan");
        assert_eq!(
            s.state()["resources"][0]["directives"]["prevent_destroy"],
            serde_json::json!({ "kind": "explicit", "value": true }),
        );
        let output = if saved {
            s.success(&["plan", "--out", "missing.plan.json", "."]);
            s.success(&["apply", "--auto-approve", "missing.plan.json"])
        } else {
            s.success(&["apply", "--auto-approve", "."])
        };
        assert!(
            output.contains(&format!(
                "{REMOVED} (prevent_destroy row; nothing was deleted)\n"
            )),
            "apply must identify the persisted protection: {output}"
        );
        s.assert_retired();
        s.assert_no_delete();
    }
}

#[test]
fn destroy_retires_absent_orphan_with_default_prevent_destroy_note() {
    let s = Scenario::new("default_protected");
    s.remove_object("r");
    s.configure("orphan");
    assert_eq!(
        s.state()["resources"][0]["directives"]["prevent_destroy"],
        serde_json::json!({ "kind": "unspecified" }),
    );
    let output = s.success(&["destroy", "--auto-approve", "."]);
    assert!(
        output.contains(&format!(
            "{DEFAULT_PROTECTED_REMOVED} (prevent_destroy row; nothing was deleted)\n"
        )),
        "destroy must identify the schema-default protection: {output}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn live_apply_retires_absent_orphan_with_default_prevent_destroy_note() {
    let s = Scenario::new("default_protected");
    s.remove_object("r");
    s.configure("orphan");
    assert_eq!(
        s.state()["resources"][0]["directives"]["prevent_destroy"],
        serde_json::json!({ "kind": "unspecified" }),
    );
    let output = s.success(&["apply", "--auto-approve", "."]);
    assert!(
        output.contains(&format!(
            "{DEFAULT_PROTECTED_REMOVED} (prevent_destroy row; nothing was deleted)\n"
        )),
        "live apply must identify the schema-default protection: {output}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn destroy_retires_absent_and_deletes_present() {
    let s = Scenario::new("mixed");
    s.remove_object("r");
    let output = s.success(&["destroy", "--auto-approve", "."]);
    assert!(
        output.contains(REMOVED),
        "destroy must explain retirement: {output}"
    );
    assert!(
        output.contains("Plan: 1 to destroy, 1 to remove from state.\n"),
        "{output}"
    );
    assert!(
        output.contains("Destroy complete! 1 resources destroyed, 1 removed from state.\n"),
        "{output}"
    );
    s.assert_retired();
    let deletes = fs::read_to_string(s.project.path().join("deletes.log")).unwrap();
    assert!(deletes.contains("test.resource.s"), "{deletes}");
    assert!(!deletes.contains("test.resource.r"), "{deletes}");
}

#[test]
fn destroy_read_failure_preserves_absent_row() {
    let s = Scenario::new("single");
    s.remove_object("r");
    let before = s.state_bytes();
    let output = s.run(
        &["destroy", "--auto-approve", "."],
        &[("CARINA_MOCK_READ_FAIL_FOR", "test.resource.r")],
    );
    assert!(
        !output.status.success(),
        "destroy must fail on read error: {}",
        text(&output)
    );
    assert_eq!(s.state_bytes(), before);
    s.assert_no_delete();
}

#[test]
fn failed_live_reads_preserve_rows_with_partial_read_markers() {
    use carina_core::resource::{PartialReadMarker, PendingReRead};
    for pending in [
        PendingReRead::not_found(),
        PendingReRead::read_failed("denied"),
    ] {
        for orphan in [false, true] {
            let s = Scenario::new("single");
            s.remove_object("r");
            if orphan {
                s.configure("orphan");
            }
            let marker =
                PartialReadMarker::new(pending.clone(), ["computed".to_owned()].into()).unwrap();
            let mut state = s.state();
            state["resources"][0]["current"]["partial_read"] =
                serde_json::to_value(marker).unwrap();
            fs::write(
                s.project.path().join("carina.state.json"),
                serde_json::to_vec_pretty(&state).unwrap(),
            )
            .unwrap();
            let before = s.state_bytes();
            for args in [
                vec!["plan", "--out", "failed.plan.json", "."],
                vec!["destroy", "--auto-approve", "."],
            ] {
                let output = s.run(&args, &[("CARINA_MOCK_READ_FAIL_FOR", "*")]);
                let rendered = text(&output);
                assert!(
                    !output.status.success(),
                    "{args:?} must fail its live read: {rendered}"
                );
                assert!(rendered.contains("CARINA_MOCK_READ_FAIL_FOR"), "{rendered}");
                assert!(
                    !rendered.contains("remove from state") && !rendered.contains(REMOVED),
                    "{rendered}"
                );
                assert!(
                    !s.project.path().join("failed.plan.json").exists(),
                    "a failed read must not publish a Remove plan"
                );
                assert_eq!(
                    s.state_bytes(),
                    before,
                    "a partial-read marker cannot authorize retirement"
                );
                s.assert_no_delete();
            }
        }
    }
}

#[test]
fn provider_alias_missing_row_is_retired_by_orphan_apply_and_destroy() {
    for command in ["apply", "destroy"] {
        let s = Scenario::new("alias");
        assert_eq!(
            s.state()["resources"][0]["directives"]["provider_instance"],
            "east"
        );
        s.remove_object("r");
        if command == "apply" {
            s.configure("alias_orphan");
        }
        let output = s.success(&[command, "--auto-approve", "."]);
        assert!(
            output.contains(REMOVED),
            "{command} must retire the aliased row: {output}"
        );
        s.assert_retired();
        s.assert_no_delete();
    }
}

#[test]
fn orphan_plan_is_read_only_and_apply_retires() {
    let s = Scenario::new("single");
    s.remove_object("r");
    s.configure("orphan");
    let before = s.state_bytes();
    let output = s.run(&["plan", "--detailed-exitcode", "."], &[]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "orphan plan must show removal: {}",
        text(&output)
    );
    let plan = text(&output);
    println!("Orphan plan:\n{plan}");
    assert!(
        plan.contains("mock.test.resource")
            && plan.contains("remove from state")
            && plan.contains("resource no longer exists"),
        "plan must show address, removal and reason: {plan}"
    );
    assert_eq!(
        s.state_bytes(),
        before,
        "plan must preserve state bytes and serial"
    );
    let output = s.success(&["apply", "--auto-approve", "."]);
    assert!(
        output.contains(REMOVED),
        "apply must explain retirement: {output}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn orphan_read_failure_preserves_row() {
    let s = Scenario::new("single");
    s.remove_object("r");
    s.configure("orphan");
    let before = s.state_bytes();
    for args in [vec!["plan", "."], vec!["apply", "--auto-approve", "."]] {
        let output = s.run(
            &args,
            &[("CARINA_MOCK_READ_FAIL_FOR", "mock.test.resource.r")],
        );
        assert!(
            !output.status.success(),
            "orphan read failure must fail {args:?}: {}",
            text(&output)
        );
        assert_eq!(s.state_bytes(), before);
    }
    s.assert_no_delete();
}

#[test]
fn config_present_absent_is_recreated() {
    let s = Scenario::new("single");
    let (identifier, _) = s.remove_object("r");
    let output = s.success(&["apply", "--auto-approve", "."]);
    assert!(!output.contains(REMOVED), "{output}");
    assert_eq!(s.state()["resources"].as_array().unwrap().len(), 1);
    let recreated_identifier = mock_state::identifier(s.project.path(), "r");
    assert_ne!(
        recreated_identifier, identifier,
        "recreation must record the new provider instance"
    );
    let store: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("mock-state.json")).unwrap())
            .unwrap();
    assert!(
        store["states"].get(recreated_identifier).is_some(),
        "configured resource must be recreated"
    );
    assert!(
        store["states"].get(identifier).is_none(),
        "the old provider instance remains absent"
    );
}

#[test]
fn retirement_survives_later_create_failure() {
    let s = Scenario::new("single");
    s.remove_object("r");
    s.configure("create_failure");
    let output = s.run(
        &["apply", "--auto-approve", "."],
        &[("CARINA_MOCK_CREATE_FAIL_FOR", "test.resource.bad")],
    );
    assert!(
        !output.status.success(),
        "injected create must fail: {}",
        text(&output)
    );
    s.assert_retired();
    assert!(
        text(&output).contains(REMOVED),
        "apply must explain retirement: {}",
        text(&output)
    );
    s.assert_no_delete();
}

#[test]
fn saved_plan_retires_still_missing_row() {
    let s = Scenario::new("single");
    s.saved_orphan();
    let output = s.success(&["apply", "--auto-approve", "missing.plan.json"]);
    assert!(
        output.contains(REMOVED),
        "saved apply must explain retirement: {output}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn saved_plan_after_state_refresh_reports_already_removed() {
    let s = Scenario::new("single");
    s.saved_orphan();
    s.success(&["state", "refresh", "."]);
    s.assert_retired();
    let output = s.success(&["apply", "--auto-approve", "missing.plan.json"]);
    assert!(
        output.contains("mock.test.resource r: already removed from state\n"),
        "{output}"
    );
    assert!(
        output.contains("Apply complete! 0 changes applied.\n"),
        "{output}"
    );
    assert!(!output.contains(REMOVED), "{output}");
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn saved_plan_deposed_only_row_reports_already_removed() {
    let s = Scenario::new("single");
    s.saved_orphan();
    let deposed = s.depose_current();
    let output = s.run(
        &["apply", "--auto-approve", "missing.plan.json"],
        &[("CARINA_MOCK_READ_FAIL_FOR", "*")],
    );
    let rendered = text(&output);
    assert!(output.status.success(), "{rendered}");
    assert!(
        rendered.contains("mock.test.resource r: already removed from state\n"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Apply complete! 0 changes applied.\n"),
        "{rendered}"
    );
    assert!(!rendered.contains(REMOVED), "{rendered}");
    assert_eq!(s.state()["resources"][0]["current"]["kind"], "none");
    assert_eq!(s.state()["resources"][0]["deposed"], deposed);
    s.assert_no_delete();
}

#[test]
fn saved_plan_reappeared_resource_is_drift() {
    for current_removed in [false, true] {
        let s = Scenario::new("single");
        let (identifier, object) = s.remove_object("r");
        s.configure("orphan");
        s.success(&["plan", "--out", "missing.plan.json", "."]);
        let plan: Value =
            serde_json::from_slice(&fs::read(s.project.path().join("missing.plan.json")).unwrap())
                .unwrap();
        assert_eq!(plan["current_states"][0]["current"]["status"], "absent");
        if current_removed {
            fs::write(
                s.project.path().join("main.crn"),
                "removed { from = mock.test.resource 'r' }\n",
            )
            .unwrap();
        }
        let file = s.project.path().join("mock-state.json");
        let mut store: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        store["states"][identifier] = object;
        fs::write(file, serde_json::to_vec_pretty(&store).unwrap()).unwrap();
        let before = s.state_bytes();
        let output = s.run(&["apply", "--auto-approve", "missing.plan.json"], &[]);
        assert!(
            !output.status.success(),
            "saved apply must reject reappeared resource: {}",
            text(&output)
        );
        assert!(
            text(&output).contains("Infrastructure drift detected for mock.test.resource r: the resource exists again; create a new plan before applying"),
            "{}",
            text(&output)
        );
        assert_eq!(s.state_bytes(), before);
        s.assert_no_delete();
    }
}

#[test]
fn saved_plan_read_failure_preserves_row() {
    for current_removed in [false, true] {
        let s = Scenario::new("single");
        s.saved_orphan();
        let plan: Value =
            serde_json::from_slice(&fs::read(s.project.path().join("missing.plan.json")).unwrap())
                .unwrap();
        assert_eq!(plan["current_states"][0]["current"]["status"], "absent");
        if current_removed {
            fs::write(
                s.project.path().join("main.crn"),
                "removed { from = mock.test.resource 'r' }\n",
            )
            .unwrap();
        }
        let before = s.state_bytes();
        let output = s.run(
            &["apply", "--auto-approve", "missing.plan.json"],
            &[("CARINA_MOCK_READ_FAIL_FOR", "*")],
        );
        assert!(
            !output.status.success(),
            "saved apply must fail on read error: {}",
            text(&output)
        );
        assert_eq!(s.state_bytes(), before);
        s.assert_no_delete();
    }
}

#[test]
fn saved_plan_remove_without_snapshot_executes_as_recorded() {
    let s = Scenario::new("single");
    s.saved_orphan();
    let file = s.project.path().join("missing.plan.json");
    let mut plan: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(plan["plan"]["effects"].as_array().unwrap().len(), 1);
    assert!(plan["plan"]["effects"][0].get("Remove").is_some());
    assert_eq!(plan["current_states"].as_array().unwrap().len(), 1);
    plan["current_states"] = serde_json::json!([]);
    fs::write(file, serde_json::to_vec_pretty(&plan).unwrap()).unwrap();
    let output = s.run(
        &["apply", "--auto-approve", "missing.plan.json"],
        &[("CARINA_MOCK_READ_FAIL_FOR", "*")],
    );
    let rendered = text(&output);
    assert!(output.status.success(), "{rendered}");
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn saved_plan_explicit_remove_executes_after_source_becomes_unloadable() {
    let s = Scenario::new("single");
    s.configure("orphan");
    fs::write(
        s.project.path().join("main.crn"),
        "removed { from = mock.test.resource 'r' }\n",
    )
    .unwrap();
    s.success(&["plan", "--out", "removed.plan.json", "."]);
    let file = s.project.path().join("removed.plan.json");
    let plan: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(plan["plan"]["effects"].as_array().unwrap().len(), 1);
    assert!(plan["plan"]["effects"][0].get("Remove").is_some());
    assert!(plan["current_states"].as_array().unwrap().is_empty());
    fs::write(s.project.path().join("main.crn"), "let invalid =\n").unwrap();
    let output = s.run(
        &["apply", "--auto-approve", "removed.plan.json"],
        &[("CARINA_MOCK_READ_FAIL_FOR", "*")],
    );
    let rendered = text(&output);
    assert!(output.status.success(), "{rendered}");
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn synthesized_absence_never_removes_a_row() {
    let s = Scenario::new("single");
    s.configure("mixed");
    let before = s.state_bytes();
    let plan = s.success(&["plan", "."]);
    assert!(!plan.contains("remove from state"), "{plan}");
    assert_eq!(s.state_bytes(), before);
    let output = s.success(&["apply", "--auto-approve", "."]);
    assert!(!output.contains(REMOVED), "{output}");
    assert_eq!(s.state()["resources"].as_array().unwrap().len(), 2);
}

#[test]
fn state_refresh_missing_row_output_stays_identical() {
    let s = Scenario::new("single");
    s.remove_object("r");
    let output = s.success(&["state", "refresh", "."]);
    assert!(
        output.contains("mock.test.resource \"r\":\n    - resource no longer exists\n"),
        "{output}"
    );
    assert!(
        output.contains("State refreshed: 1 resource updated, 0 resources unchanged"),
        "{output}"
    );
    assert!(
        !output.contains(REMOVED),
        "state refresh retains its existing output: {output}"
    );
    s.assert_retired();
}

#[test]
fn state_refresh_deposed_only_row_output_stays_identical() {
    assert_deposed_only_refresh_output("orphan");
}

#[test]
fn state_refresh_configured_deposed_only_row_output_stays_identical() {
    assert_deposed_only_refresh_output("single");
}

fn assert_deposed_only_refresh_output(fixture: &str) {
    let s = Scenario::new("single");
    let deposed = s.depose_current();
    s.configure(fixture);
    let output = s.success(&["state", "refresh", "."]);
    assert!(
        !output.contains("mock.test.resource \"r\""),
        "main prints no resource block for a deposed-only row: {output}"
    );
    assert_eq!(
        output
            .lines()
            .find(|line| line.starts_with("State refreshed:")),
        Some(
            "State refreshed: 0 resources updated, 0 resources unchanged, 0 deposed generations reconciled (0 removed, 0 updated, 1 unchanged)."
        ),
        "deposed-only rows must retain main's exact summary: {output}"
    );
    assert_eq!(
        output,
        format!(
            concat!(
                "Acquiring state lock...\n  ✓ Lock acquired\nUsing mock provider\n\n",
                "Refreshing state...\n\n",
                "State refreshed: 0 resources updated, 0 resources unchanged, ",
                "0 deposed generations reconciled (0 removed, 0 updated, 1 unchanged).\n",
                "  ✓ State saved (serial: {})\n",
                "  ✓ Lock released\n",
            ),
            s.state()["serial"],
        ),
    );
    assert_eq!(s.state()["resources"][0]["current"]["kind"], "none");
    assert_eq!(s.state()["resources"][0]["deposed"], deposed);
    assert!(!output.contains(REMOVED), "{output}");
    s.assert_no_delete();
}

#[test]
fn cached_plan_and_destroy_do_not_retire_without_a_live_read() {
    let s = Scenario::new("single");
    s.remove_object("r");
    s.configure("orphan");
    let before = s.state_bytes();
    let plan = s.success(&["plan", "--refresh=false", "."]);
    assert!(!plan.contains("remove from state"), "{plan}");
    assert_eq!(s.state_bytes(), before);
    let output = s.success(&["destroy", "--refresh=false", "--auto-approve", "."]);
    assert!(!output.contains(REMOVED), "{output}");
    s.assert_retired();
    assert!(
        s.project.path().join("deletes.log").exists(),
        "cached destroy retains its provider-delete behavior"
    );
}

#[test]
fn mixed_read_failure_keeps_all_rows_before_mutation() {
    for args in [
        vec!["apply", "--auto-approve", "."],
        vec!["destroy", "--auto-approve", "."],
        vec!["state", "refresh", "."],
    ] {
        let s = Scenario::new("mixed");
        s.remove_object("r");
        s.configure("orphan");
        let before = s.state_bytes();
        let output = s.run(&args, &[("CARINA_MOCK_READ_FAIL_FOR", "test.resource.s")]);
        assert!(
            !output.status.success(),
            "mixed read failure must fail {args:?}: {}",
            text(&output)
        );
        assert_eq!(
            s.state_bytes(),
            before,
            "a failed refresh phase must not retire other rows"
        );
        s.assert_no_delete();
    }
}

#[test]
fn saved_plan_rejects_changed_route_and_unreadable_current() {
    for route_changed in [true, false] {
        let s = Scenario::new("single");
        s.saved_orphan();
        let mut state = s.state();
        if route_changed {
            state["resources"][0]["directives"]["provider_instance"] = Value::from("alias");
        } else {
            state["resources"][0]["current"]["kind"] = Value::from("missing_identifier");
            state["resources"][0]["current"]
                .as_object_mut()
                .unwrap()
                .remove("identifier");
        }
        fs::write(
            s.project.path().join("carina.state.json"),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();
        let before = s.state_bytes();
        let output = s.run(&["apply", "--auto-approve", "missing.plan.json"], &[]);
        assert!(
            !output.status.success(),
            "changed persisted target must require replan: {}",
            text(&output)
        );
        assert!(
            text(&output).contains("persisted lifecycle or provider route changed"),
            "{}",
            text(&output)
        );
        assert_eq!(s.state_bytes(), before);
        s.assert_no_delete();
    }
}

#[test]
fn old_empty_saved_plan_does_not_infer_removal_from_snapshot() {
    let s = Scenario::new("single");
    s.saved_orphan();
    let file = s.project.path().join("missing.plan.json");
    let mut plan: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(plan["plan"]["effects"].as_array().unwrap().len(), 1);
    assert!(
        plan["plan"]["effects"][0].get("Remove").is_some(),
        "automatic intent uses existing Remove"
    );
    plan["plan"]["effects"] = Value::Array(vec![]);
    fs::write(file, serde_json::to_vec_pretty(&plan).unwrap()).unwrap();
    let before = s.state_bytes();
    let output = s.success(&["apply", "--auto-approve", "missing.plan.json"]);
    assert!(!output.contains(REMOVED), "{output}");
    assert_eq!(s.state_bytes(), before);
    s.assert_no_delete();
}

#[test]
fn explicit_removed_is_providerless_and_state_forget_still_refuses() {
    let s = Scenario::new("single");
    s.remove_object("r");
    let before = s.state_bytes();
    let output = s.run(
        &[
            "state",
            "forget",
            "mock.test.resource",
            "r",
            "--auto-approve",
            ".",
        ],
        &[],
    );
    assert!(
        !output.status.success(),
        "ordinary applied rows cannot use state forget: {}",
        text(&output)
    );
    assert_eq!(s.state_bytes(), before);
    s.configure("orphan");
    fs::write(
        s.project.path().join("main.crn"),
        "removed { from = mock.test.resource 'r' }\n",
    )
    .unwrap();
    let output = s.run(
        &["apply", "--auto-approve", "."],
        &[("CARINA_MOCK_READ_FAIL_FOR", "*")],
    );
    assert!(
        output.status.success(),
        "explicit removed must skip provider reads: {}",
        text(&output)
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn explicit_removed_saved_plan_is_providerless() {
    let s = Scenario::new("single");
    s.configure("orphan");
    fs::write(
        s.project.path().join("main.crn"),
        "removed { from = mock.test.resource 'r' }\n",
    )
    .unwrap();
    let before = s.state_bytes();
    for args in [
        vec!["plan", "--out", "removed.plan.json", "."],
        vec!["apply", "--auto-approve", "removed.plan.json"],
    ] {
        let output = s.run(&args, &[("CARINA_MOCK_READ_FAIL_FOR", "*")]);
        assert!(
            output.status.success(),
            "explicit removed must skip provider reads: {}",
            text(&output)
        );
        if args[0] == "plan" {
            assert_eq!(s.state_bytes(), before);
        }
    }
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn explicit_removed_saved_plan_executes_as_recorded_after_source_edit() {
    for (initial, orphan) in [("single", "orphan"), ("alias", "alias_orphan")] {
        for refresh in ["--refresh=true", "--refresh=false"] {
            let s = Scenario::new(initial);
            s.configure(orphan);
            fs::write(
                s.project.path().join("main.crn"),
                "removed { from = mock.test.resource 'r' }\n",
            )
            .unwrap();
            let before = s.state_bytes();
            for args in [
                vec!["plan", refresh, "--out", "removed.plan.json", "."],
                vec!["apply", "--auto-approve", "removed.plan.json"],
            ] {
                let output = s.run(&args, &[("CARINA_MOCK_READ_FAIL_FOR", "*")]);
                assert!(output.status.success(), "{args:?}: {}", text(&output));
                if args[0] == "plan" {
                    let plan: Value = serde_json::from_slice(
                        &fs::read(s.project.path().join("removed.plan.json")).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(plan["plan"]["effects"].as_array().unwrap().len(), 1);
                    assert!(plan["plan"]["effects"][0].get("Remove").is_some());
                    assert!(plan["current_states"].as_array().unwrap().is_empty());
                    assert_eq!(s.state_bytes(), before);
                    s.configure(orphan);
                }
            }
            s.assert_retired();
            s.assert_no_delete();
        }
    }
}

#[test]
fn retained_deferred_loop_child_is_still_configured() {
    let s = Scenario::new("deferred_seed");
    let state = s.state();
    let rows = state["resources"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        2,
        "seed apply must create the source and its child"
    );
    for row in rows {
        s.remove_object(row["identity"].as_str().unwrap());
    }
    s.configure("deferred_unknown");
    let before = s.state_bytes();
    let plan = s.success(&["plan", "--out", "deferred.plan.json", "."]);
    assert!(
        !plan.contains("remove from state"),
        "a retained deferred loop can still produce its child: {plan}"
    );
    let saved: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("deferred.plan.json")).unwrap())
            .unwrap();
    let effects = saved["plan"]["effects"].as_array().unwrap();
    assert!(
        effects
            .iter()
            .any(|effect| effect.get("DeferredCreate").is_some()),
        "fixture must retain an unresolved loop: {saved}"
    );
    assert!(
        !effects.iter().any(|effect| effect.get("Remove").is_some()),
        "provisional children are not final orphans: {saved}"
    );
    assert_eq!(s.state_bytes(), before);
    s.assert_no_delete();
}

#[derive(Clone, Copy)]
enum ReadAnswer {
    Absent,
    NotFoundError,
    Failure,
}

impl ReadAnswer {
    fn controls(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Absent => &[],
            Self::NotFoundError => &[("CARINA_MOCK_READ_NOT_FOUND_ERROR_FOR", "test.resource.r")],
            Self::Failure => &[("CARINA_MOCK_READ_FAIL_FOR", "test.resource.r")],
        }
    }
}

impl Scenario {
    fn prepare_read_answer(&self, answer: ReadAnswer) -> String {
        let identifier = mock_state::identifier(self.project.path(), "r");
        if !matches!(answer, ReadAnswer::NotFoundError) {
            self.remove_object("r");
        }
        identifier
    }
}

fn clean_success(output: &Output) -> String {
    assert!(output.status.success(), "{}", text(output));
    assert!(output.stderr.is_empty(), "{}", text(output));
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn assert_read_failure_preserved(s: &Scenario, output: &Output, before: &[u8]) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{}", text(output));
    assert!(stderr.contains("CARINA_MOCK_READ_FAIL_FOR"), "{stderr}");
    assert!(!stdout.contains("resource no longer exists"), "{stdout}");
    assert!(!stdout.contains("remove from state"), "{stdout}");
    assert!(!stdout.contains(REMOVED), "{stdout}");
    assert_eq!(s.state_bytes(), before);
    assert_eq!(s.state()["resources"].as_array().unwrap().len(), 1);
    s.assert_no_delete();
}

fn assert_refresh_current_answer(orphan: bool, answer: ReadAnswer) {
    let s = Scenario::new("single");
    // Keep the mock object for the NotFound-error cases: ignoring the control
    // would return Found and fail these assertions, rather than passing via
    // the mock's ordinary absent-result behavior.
    if !matches!(answer, ReadAnswer::NotFoundError) {
        s.remove_object("r");
    }
    if orphan {
        s.configure("orphan");
    }
    let before = s.state_bytes();
    let output = s.run(&["state", "refresh", "."], answer.controls());
    if matches!(answer, ReadAnswer::Failure) {
        assert_read_failure_preserved(&s, &output, &before);
        return;
    }
    let stdout = clean_success(&output);
    let suffix = if orphan { " (orphan)" } else { "" };
    assert!(
        stdout.contains(&format!(
            "mock.test.resource \"r\"{suffix}:\n    - resource no longer exists\n"
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("State refreshed: 1 resource updated, 0 resources unchanged."),
        "{stdout}"
    );
    assert!(!stdout.contains(REMOVED), "{stdout}");
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn state_refresh_configured_absent_drops_row() {
    assert_refresh_current_answer(false, ReadAnswer::Absent);
}

#[test]
fn state_refresh_configured_not_found_error_drops_row() {
    assert_refresh_current_answer(false, ReadAnswer::NotFoundError);
}

#[test]
fn state_refresh_configured_read_error_fails_and_keeps_row() {
    assert_refresh_current_answer(false, ReadAnswer::Failure);
}

#[test]
fn state_refresh_orphan_absent_drops_row() {
    assert_refresh_current_answer(true, ReadAnswer::Absent);
}

#[test]
fn state_refresh_orphan_not_found_error_drops_row() {
    assert_refresh_current_answer(true, ReadAnswer::NotFoundError);
}

#[test]
fn state_refresh_orphan_read_error_fails_and_keeps_row() {
    assert_refresh_current_answer(true, ReadAnswer::Failure);
}

fn assert_refresh_deposed_answer(answer: ReadAnswer) {
    for fixture in ["single", "orphan"] {
        let s = Scenario::new("single");
        let identifier = s.prepare_read_answer(answer);
        let deposed = s.depose_current();
        s.configure(fixture);
        let before = s.state();
        let output = s.run(&["state", "refresh", "."], answer.controls());
        assert!(output.status.success(), "{}", text(&output));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if matches!(answer, ReadAnswer::Failure) {
            assert!(stderr.contains("Warning: failed refreshing"), "{stderr}");
            assert!(stderr.contains("CARINA_MOCK_READ_FAIL_FOR"), "{stderr}");
            assert!(stdout.contains("0 deposed generations reconciled (0 removed, 0 updated, 0 unchanged), 1 failed."), "{stdout}");
            assert!(!stdout.contains("resource no longer exists"), "{stdout}");
            assert_eq!(s.state()["resources"], before["resources"]);
            assert_eq!(s.state()["resources"][0]["deposed"], deposed);
        } else {
            assert!(stderr.is_empty(), "{stderr}");
            assert!(stdout.contains(&format!(
            "mock.test.resource \"r\" (deposed 00000000-0000-4000-8000-000000000001 {identifier}):\n    - resource no longer exists\n"
        )), "{stdout}");
            assert!(
                stdout.contains(
                    "1 deposed generation reconciled (1 removed, 0 updated, 0 unchanged)."
                ),
                "{stdout}"
            );
            // This fixture retains binding/authoring metadata, so removing its
            // last generation preserves that row rather than pruning a shell.
            let mut expected_rows = before["resources"].clone();
            expected_rows[0].as_object_mut().unwrap().remove("deposed");
            assert_eq!(s.state()["resources"], expected_rows);
        }
        assert!(!stdout.contains(REMOVED), "{stdout}");
        assert!(s.state()["serial"].as_u64().unwrap() > before["serial"].as_u64().unwrap());
        s.assert_no_delete();
    }
}

#[test]
fn state_refresh_deposed_absent_drops_generation() {
    assert_refresh_deposed_answer(ReadAnswer::Absent);
}

#[test]
fn state_refresh_deposed_not_found_error_drops_generation() {
    assert_refresh_deposed_answer(ReadAnswer::NotFoundError);
}

#[test]
fn state_refresh_deposed_read_error_warns_and_keeps_generation() {
    assert_refresh_deposed_answer(ReadAnswer::Failure);
}

fn assert_destroy_answer(orphan: bool, answer: ReadAnswer) {
    let s = Scenario::new("single");
    s.prepare_read_answer(answer);
    if orphan {
        s.configure("orphan");
    }
    let before = s.state_bytes();
    let output = s.run(&["destroy", "--auto-approve", "."], answer.controls());
    if matches!(answer, ReadAnswer::Failure) {
        assert_read_failure_preserved(&s, &output, &before);
        return;
    }
    let stdout = clean_success(&output);
    assert!(stdout.contains(REMOVED), "{stdout}");
    assert!(
        stdout.contains("Plan: 0 to destroy, 1 to remove from state."),
        "{stdout}"
    );
    assert!(
        stdout.contains("Destroy complete! 0 resources destroyed, 1 removed from state."),
        "{stdout}"
    );
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn destroy_configured_not_found_error_drops_row() {
    assert_destroy_answer(false, ReadAnswer::NotFoundError);
}

#[test]
fn destroy_configured_read_error_fails_and_keeps_row() {
    assert_destroy_answer(false, ReadAnswer::Failure);
}

#[test]
fn destroy_orphan_not_found_error_drops_row() {
    assert_destroy_answer(true, ReadAnswer::NotFoundError);
}

#[test]
fn destroy_orphan_read_error_fails_and_keeps_row() {
    assert_destroy_answer(true, ReadAnswer::Failure);
}

fn assert_apply_orphan_answer(saved: bool, answer: ReadAnswer) {
    let s = Scenario::new("single");
    if saved {
        if matches!(answer, ReadAnswer::NotFoundError) {
            // Save an absent observation without removing the mock object.
            s.configure("orphan");
            let plan = s.run(
                &["plan", "--out", "missing.plan.json", "."],
                answer.controls(),
            );
            clean_success(&plan);
        } else {
            s.saved_orphan();
        }
    } else {
        s.prepare_read_answer(answer);
        s.configure("orphan");
    }
    let before = s.state_bytes();
    let target = if saved { "missing.plan.json" } else { "." };
    let output = s.run(&["apply", "--auto-approve", target], answer.controls());
    if matches!(answer, ReadAnswer::Failure) {
        assert_read_failure_preserved(&s, &output, &before);
        return;
    }
    let stdout = clean_success(&output);
    assert!(stdout.contains("mock.test.resource"), "{stdout}");
    assert!(stdout.contains("remove from state"), "{stdout}");
    assert!(stdout.contains("1 to remove from state"), "{stdout}");
    assert!(stdout.contains(REMOVED), "{stdout}");
    assert!(stdout.contains("Apply complete!"), "{stdout}");
    s.assert_retired();
    s.assert_no_delete();
}

#[test]
fn apply_orphan_not_found_error_plans_remove_and_drops_row() {
    assert_apply_orphan_answer(false, ReadAnswer::NotFoundError);
}

#[test]
fn apply_orphan_read_error_fails_and_keeps_row() {
    assert_apply_orphan_answer(false, ReadAnswer::Failure);
}

#[test]
fn saved_plan_orphan_locked_not_found_error_drops_row() {
    assert_apply_orphan_answer(true, ReadAnswer::NotFoundError);
}

#[test]
fn saved_plan_orphan_locked_read_error_fails_and_keeps_row() {
    assert_apply_orphan_answer(true, ReadAnswer::Failure);
}

#[test]
fn saved_plan_orphan_locked_absent_drops_row() {
    assert_apply_orphan_answer(true, ReadAnswer::Absent);
}

#[test]
fn apply_orphan_absent_plans_remove_and_drops_row() {
    assert_apply_orphan_answer(false, ReadAnswer::Absent);
}

fn assert_plan_orphan_answer(answer: ReadAnswer) {
    let s = Scenario::new("single");
    s.prepare_read_answer(answer);
    s.configure("orphan");
    let before = s.state_bytes();
    let output = s.run(
        &["plan", "--out", "orphan.plan.json", "."],
        answer.controls(),
    );
    if matches!(answer, ReadAnswer::Failure) {
        assert_read_failure_preserved(&s, &output, &before);
        return;
    }
    let stdout = clean_success(&output);
    assert!(stdout.contains("1 to remove from state"), "{stdout}");
    let plan: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("orphan.plan.json")).unwrap())
            .unwrap();
    let effects = plan["plan"]["effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1);
    assert!(effects[0].get("Remove").is_some(), "{plan}");
    assert_eq!(s.state_bytes(), before);
    s.assert_no_delete();
}

#[test]
fn plan_orphan_absent_plans_remove_and_keeps_state() {
    assert_plan_orphan_answer(ReadAnswer::Absent);
}

#[test]
fn plan_orphan_not_found_error_plans_remove_and_keeps_state() {
    assert_plan_orphan_answer(ReadAnswer::NotFoundError);
}

#[test]
fn plan_orphan_read_error_fails_and_keeps_row() {
    assert_plan_orphan_answer(ReadAnswer::Failure);
}

fn assert_failed_update_recovery_answer(answer: ReadAnswer) {
    let s = Scenario::new("single");
    let identifier = mock_state::identifier(s.project.path(), "r");
    fs::write(
        s.project.path().join("main.crn"),
        "let r = mock.test.resource { name = \"r\" comment = \"changed\" }\n",
    )
    .unwrap();
    let before = s.state();
    let recovery_answer = match answer {
        ReadAnswer::Absent => "absent",
        ReadAnswer::NotFoundError => "not_found_error",
        ReadAnswer::Failure => "failure",
    };
    // Planning reads the present object normally. Only the read after the
    // failed provider update receives the injected answer.
    let output = s.run(
        &["apply", "--auto-approve", "."],
        &[
            ("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.r"),
            ("CARINA_MOCK_RECOVERY_READ_ANSWER", recovery_answer),
        ],
    );
    let rendered = text(&output);
    assert!(
        !output.status.success(),
        "failed update must fail apply: {rendered}"
    );
    assert!(
        rendered.contains("CARINA_MOCK_UPDATE_FAIL_FOR"),
        "{rendered}"
    );
    if matches!(answer, ReadAnswer::Failure) {
        assert!(
            rendered.contains("CARINA_MOCK_RECOVERY_READ_ANSWER"),
            "{rendered}"
        );
        assert_eq!(s.state()["resources"], before["resources"]);
    } else {
        s.assert_retired();
    }
    let store: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("mock-state.json")).unwrap())
            .unwrap();
    assert!(
        store["states"].get(&identifier).is_some(),
        "the original object must survive every injected recovery read answer"
    );
    s.assert_no_delete();
}

#[test]
fn failed_update_recovery_absent_drops_row() {
    assert_failed_update_recovery_answer(ReadAnswer::Absent);
}

#[test]
fn failed_update_recovery_not_found_error_drops_row() {
    assert_failed_update_recovery_answer(ReadAnswer::NotFoundError);
}

#[test]
fn failed_update_recovery_read_error_keeps_row() {
    assert_failed_update_recovery_answer(ReadAnswer::Failure);
}

fn assert_saved_plan_historical_answer(answer: ReadAnswer) {
    let s = Scenario::new("single");
    fs::write(s.project.path().join("main.crn"),
        "let r = mock.test.resource { name = \"r\" comment = secret(\"historical-secret-4288\") }\n").unwrap();
    s.success(&["apply", "--auto-approve", "."]);
    s.configure("orphan");
    s.success(&["plan", "--out", "historical.plan.json", "."]);
    let plan: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("historical.plan.json")).unwrap())
            .unwrap();
    assert!(
        plan["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect.get("Delete").is_some()),
        "{plan}"
    );
    assert!(
        plan.to_string().contains("RedactedSecret"),
        "the orphan must require HistoricalStateVerifier: {plan}"
    );
    s.prepare_read_answer(answer);
    let before = s.state_bytes();
    let mock_before = fs::read(s.project.path().join("mock-state.json")).unwrap();
    let output = s.run(
        &["apply", "--auto-approve", "historical.plan.json"],
        answer.controls(),
    );
    let rendered = text(&output);
    assert!(!output.status.success(), "{rendered}");
    if matches!(answer, ReadAnswer::Failure) {
        assert!(rendered.contains("CARINA_MOCK_READ_FAIL_FOR"), "{rendered}");
    } else {
        assert!(
            rendered.contains("orphan resource mock.test.resource.r no longer exists"),
            "{rendered}"
        );
    }
    assert_eq!(s.state_bytes(), before);
    assert_eq!(
        fs::read(s.project.path().join("mock-state.json")).unwrap(),
        mock_before
    );
    assert!(!rendered.contains("historical-secret-4288"), "{rendered}");
    s.assert_no_delete();
}

#[test]
fn saved_plan_historical_absent_rejects_vanished_secret_orphan() {
    assert_saved_plan_historical_answer(ReadAnswer::Absent);
}

#[test]
fn saved_plan_historical_not_found_error_rejects_vanished_secret_orphan() {
    assert_saved_plan_historical_answer(ReadAnswer::NotFoundError);
}

#[test]
fn saved_plan_historical_read_error_keeps_secret_orphan() {
    assert_saved_plan_historical_answer(ReadAnswer::Failure);
}

fn assert_plan_configured_create(answer: ReadAnswer) {
    let s = Scenario::new("single");
    s.prepare_read_answer(answer);
    let before = s.state_bytes();
    let output = s.run(
        &["plan", "--out", "create.plan.json", "."],
        answer.controls(),
    );
    let stdout = clean_success(&output);
    assert!(
        stdout.contains("Plan: 1 to add, 0 to change, 0 to destroy."),
        "{stdout}"
    );
    assert!(!stdout.contains("remove from state"), "{stdout}");
    let plan: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("create.plan.json")).unwrap())
            .unwrap();
    let effects = plan["plan"]["effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1);
    assert!(effects[0].get("Create").is_some(), "{plan}");
    assert_eq!(s.state_bytes(), before);
    s.assert_no_delete();
}

#[test]
fn apply_configured_not_found_error_plans_create_and_recreates_row() {
    let s = Scenario::new("single");
    let old_identifier = s.prepare_read_answer(ReadAnswer::NotFoundError);
    let output = s.run(
        &["apply", "--auto-approve", "."],
        ReadAnswer::NotFoundError.controls(),
    );
    let stdout = clean_success(&output);
    assert!(
        stdout.contains("Plan: 1 to add, 0 to change, 0 to destroy."),
        "{stdout}"
    );
    assert!(
        stdout.contains("Apply complete! 1 changes applied."),
        "{stdout}"
    );
    assert!(!stdout.contains(REMOVED), "{stdout}");
    let state = s.state();
    let rows = state["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].get("deposed").is_none(),
        "an evidenced absent identifier must not become deposed: {state}"
    );
    let identifier = mock_state::identifier(s.project.path(), "r");
    assert_ne!(identifier, old_identifier);
    assert_eq!(rows[0]["current"]["identifier"], identifier);
    let store: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("mock-state.json")).unwrap())
            .unwrap();
    assert!(store["states"].get(&identifier).is_some());
    assert!(
        store["states"].get(&old_identifier).is_some(),
        "the NotFound-error control must leave the original mock object present"
    );
    s.assert_no_delete();
}

#[test]
fn plan_configured_absent_plans_create_and_keeps_state() {
    assert_plan_configured_create(ReadAnswer::Absent);
}

#[test]
fn plan_configured_not_found_error_plans_create_and_keeps_state() {
    assert_plan_configured_create(ReadAnswer::NotFoundError);
}

fn assert_configured_read_failure(args: &[&str]) {
    let s = Scenario::new("single");
    s.remove_object("r");
    let before = s.state_bytes();
    let output = s.run(args, ReadAnswer::Failure.controls());
    assert_read_failure_preserved(&s, &output, &before);
}

#[test]
fn plan_configured_read_error_fails_and_keeps_row() {
    assert_configured_read_failure(&["plan", "."]);
}

#[test]
fn apply_configured_read_error_fails_and_keeps_row() {
    assert_configured_read_failure(&["apply", "--auto-approve", "."]);
}

fn assert_saved_plan_configured_answer(answer: ReadAnswer) {
    let s = Scenario::new("single");
    let planning_answer = if matches!(answer, ReadAnswer::Failure) {
        ReadAnswer::NotFoundError
    } else {
        answer
    };
    let old_identifier = s.prepare_read_answer(planning_answer);
    let before = s.state_bytes();
    let plan = s.run(
        &["plan", "--out", "configured.plan.json", "."],
        planning_answer.controls(),
    );
    clean_success(&plan);
    let saved: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("configured.plan.json")).unwrap())
            .unwrap();
    let effects = saved["plan"]["effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "{saved}");
    assert!(effects[0].get("Create").is_some(), "{saved}");
    assert_eq!(s.state_bytes(), before, "planning must retain the old row");
    let store_before = fs::read(s.project.path().join("mock-state.json")).unwrap();
    let output = s.run(
        &["apply", "--auto-approve", "configured.plan.json"],
        answer.controls(),
    );
    if matches!(answer, ReadAnswer::Failure) {
        assert_read_failure_preserved(&s, &output, &before);
        assert_eq!(
            fs::read(s.project.path().join("mock-state.json")).unwrap(),
            store_before,
            "read failure must abort before creating a new object"
        );
        return;
    }
    let rendered = clean_success(&output);
    assert!(rendered.contains("Apply complete!"), "{rendered}");
    let state = s.state();
    let rows = state["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0]["current"]["identifier"], old_identifier);
    assert!(rows[0].get("deposed").is_none(), "{state}");
    if matches!(answer, ReadAnswer::NotFoundError) {
        let store: Value =
            serde_json::from_slice(&fs::read(s.project.path().join("mock-state.json")).unwrap())
                .unwrap();
        assert!(store["states"].get(&old_identifier).is_some());
    }
    s.assert_no_delete();
}

#[test]
fn saved_plan_configured_absent_recreates_row_without_deposing_missing_identifier() {
    assert_saved_plan_configured_answer(ReadAnswer::Absent);
}

#[test]
fn saved_plan_configured_not_found_error_recreates_row_without_deposing_missing_identifier() {
    assert_saved_plan_configured_answer(ReadAnswer::NotFoundError);
}

#[test]
fn saved_plan_configured_read_error_keeps_row() {
    assert_saved_plan_configured_answer(ReadAnswer::Failure);
}

#[test]
fn saved_plan_configured_reappeared_resource_rejects_create_and_keeps_row() {
    let s = Scenario::new("single");
    let (old_identifier, object) = s.remove_object("r");
    let before = s.state_bytes();
    s.success(&["plan", "--out", "configured.plan.json", "."]);
    let saved: Value =
        serde_json::from_slice(&fs::read(s.project.path().join("configured.plan.json")).unwrap())
            .unwrap();
    let effects = saved["plan"]["effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "{saved}");
    assert!(effects[0].get("Create").is_some(), "{saved}");
    assert_eq!(s.state_bytes(), before, "planning must retain the old row");

    // Restore the same cloud identifier after planning: only the locked live
    // re-read can distinguish this from the saved absent observation.
    let store_path = s.project.path().join("mock-state.json");
    let mut store: Value = serde_json::from_slice(&fs::read(&store_path).unwrap()).unwrap();
    store["states"][&old_identifier] = object;
    let store_before = serde_json::to_vec_pretty(&store).unwrap();
    fs::write(&store_path, &store_before).unwrap();

    let output = s.run(&["apply", "--auto-approve", "configured.plan.json"], &[]);
    let rendered = text(&output);
    assert!(!output.status.success(), "{rendered}");
    assert!(
        rendered.contains("Infrastructure drift detected")
            && rendered.contains("the resource exists again; create a new plan before applying"),
        "{rendered}"
    );
    assert!(!rendered.contains("Apply complete!"), "{rendered}");
    assert_eq!(s.state_bytes(), before, "drift must preserve the old row");
    assert_eq!(
        fs::read(&store_path).unwrap(),
        store_before,
        "drift must abort before creating or changing any object"
    );
    s.assert_no_delete();
}
