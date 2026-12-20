//! Applied top-level attribute removals must never disappear silently (carina#4351).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    state: PathBuf,
    provider_state: PathBuf,
    operations: PathBuf,
}

impl Scenario {
    fn new(case: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/non_removable_removal")
            .join(case);
        for entry in fs::read_dir(fixture).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), project.join(entry.file_name())).unwrap();
        }
        let scenario = Self {
            state: project.join("carina.state.json"),
            provider_state: project.join("mock-provider-state.json"),
            operations: project.join("mock-operations.log"),
            project,
            _temp: temp,
        };
        scenario.success(&["init", "."]);
        scenario
    }

    fn applied(case: &str) -> Self {
        let scenario = Self::new(case);
        scenario.success(&["apply", "--auto-approve", "."]);
        scenario.clear_operations();
        scenario
    }

    fn applied_legacy_create_only() -> Self {
        let scenario = Self::applied("create_only");
        let mut state = read_json(&scenario.state);
        let row = state["resources"][0].as_object_mut().unwrap();
        assert!(row.remove("explicit").is_some());
        let legacy: carina_state::ResourceState =
            serde_json::from_value(state["resources"][0].clone()).unwrap();
        assert!(legacy.stored_explicit_for_test().has_default_authoring());
        fs::write(&scenario.state, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
        scenario
    }

    fn carina(&self, args: &[&str]) -> Output {
        let binary = std::env::var_os("CARINA_REMOVAL_TEST_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_carina").into());
        let mut command = Command::new(binary);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.provider_state)
            .env("CARINA_MOCK_OP_LOG", &self.operations)
            .args(args)
            .output()
            .expect("run carina")
    }

    fn success(&self, args: &[&str]) -> Output {
        let output = self.carina(args);
        assert!(output.status.success(), "{args:?}:\n{}", text(&output));
        output
    }

    fn edit(&self) {
        fs::copy(
            self.project.join("main.crn.v2"),
            self.project.join("main.crn"),
        )
        .unwrap();
    }

    fn clear_operations(&self) {
        fs::write(&self.operations, "").unwrap();
    }

    fn assert_no_mutations(&self) {
        let operations = fs::read_to_string(&self.operations).unwrap();
        assert!(
            operations.lines().all(|line| line.starts_with("read ")),
            "provider mutations after rejected plan:\n{operations}"
        );
    }

    fn stored_row(&self) -> Value {
        read_json(&self.state)["resources"][0].clone()
    }

    fn provider_attributes(&self) -> Value {
        read_json(&self.provider_state)["states"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone()
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_removal_error(output: &Output, attribute: &str, create_only: bool) {
    let message = text(output);
    assert!(!output.status.success(), "removal must fail:\n{message}");
    assert!(message.contains("test.resource.r"), "{message}");
    assert!(message.contains(attribute), "{message}");
    assert!(message.contains("put the line back"), "{message}");
    assert_eq!(
        message.contains("must be replaced"),
        create_only,
        "{message}"
    );
}

#[test]
fn non_removable_removal_write_only_create_secret_rejects_plan_and_apply() {
    assert_write_only_removal_rejected("write_only_create", "create_secret", true);
}

#[test]
fn non_removable_removal_write_only_pinned_secret_rejects_plan_and_apply() {
    assert_write_only_removal_rejected("write_only_pinned", "pinned_secret", false);
}

fn assert_write_only_removal_rejected(case: &str, attribute: &str, create_only: bool) {
    let scenario = Scenario::applied(case);
    assert_eq!(
        scenario.stored_row()["current"]["attributes"][attribute],
        "accepted"
    );
    assert!(
        scenario.stored_row()["explicit"]["children"]
            .get(attribute)
            .is_some()
    );
    scenario.edit();
    let state = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();

    let plan = scenario.carina(&["plan", "."]);
    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    assert_removal_error(&plan, attribute, create_only);
    assert_removal_error(&apply, attribute, create_only);
    assert_eq!(plan.status.code(), Some(1), "{}", text(&plan));
    assert_eq!(apply.status.code(), plan.status.code(), "{}", text(&apply));
    assert!(text(&apply).contains("Lock acquired"), "{}", text(&apply));
    let plan_text = text(&plan);
    let error = plan_text
        .lines()
        .find(|line| line.contains("put the line back"))
        .unwrap();
    assert!(
        text(&apply).lines().any(|line| line == error),
        "{}",
        text(&apply)
    );
    assert_eq!(fs::read(&scenario.state).unwrap(), state);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    assert_eq!(scenario.provider_attributes()[attribute], "accepted");
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_write_only_password_removal_stays_an_ordinary_update_as_on_main() {
    let scenario = Scenario::applied("write_only_removable");
    scenario.edit();
    let provider = fs::read(&scenario.provider_state).unwrap();

    let plan = scenario.success(&["plan", "."]);
    assert_eq!(plan.status.code(), Some(0), "{}", text(&plan));
    // Plan body recorded from origin/main with the same fixture.
    assert!(
        text(&plan).contains(concat!(
            "Execution Plan:\n\n",
            "  ~ mock.test.resource r\n",
            "      password: 'accepted' → (removed)\n",
            "      # (1 unchanged attribute hidden)\n\n",
            "Plan: 0 to add, 1 to change, 0 to destroy."
        )),
        "{}",
        text(&plan)
    );
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    scenario.assert_no_mutations();

    scenario.success(&["apply", "--auto-approve", "."]);
    assert!(scenario.provider_attributes().get("password").is_none());
    assert!(
        scenario.stored_row()["current"]["attributes"]
            .get("password")
            .is_none()
    );
    let operations = fs::read_to_string(&scenario.operations).unwrap();
    let mutations: Vec<_> = operations
        .lines()
        .filter(|line| !line.starts_with("read "))
        .collect();
    assert_eq!(mutations, vec!["update test.resource.r"], "{operations}");
}

#[test]
fn non_removable_removal_write_only_replacement_has_expected_body_without_error() {
    let scenario = Scenario::applied("write_only_replacement");
    scenario.edit();
    let plan = scenario.success(&["plan", "."]);
    let message = text(&plan);
    let lines: Vec<_> = message
        .lines()
        .skip_while(|line| *line != "Execution Plan:")
        .collect();
    let summary = lines
        .iter()
        .position(|line| line.starts_with("Plan:"))
        .unwrap();
    assert_eq!(
        lines[..=summary].join("\n"),
        include_str!("fixtures/non_removable_removal/write_only_replacement/expected.plan.txt")
            .trim_end(),
        "{message}"
    );
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_write_only_never_authored_stays_clean_after_refresh() {
    let scenario = Scenario::applied("provider_default");
    let mut provider = read_json(&scenario.provider_state);
    let attributes = provider["states"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap();
    for key in ["create_secret", "pinned_secret"] {
        attributes[key] = json!("provider-default");
    }
    fs::write(
        &scenario.provider_state,
        serde_json::to_vec_pretty(&provider).unwrap(),
    )
    .unwrap();
    let provider_before = fs::read(&scenario.provider_state).unwrap();

    for refresh in [false, true] {
        if refresh {
            scenario.success(&["state", "refresh", "."]);
        }
        let row = scenario.stored_row();
        let decoded: carina_state::ResourceState = serde_json::from_value(row.clone()).unwrap();
        assert!(decoded.write_only_attributes().is_empty(), "{row}");
        assert!(decoded.nested_write_only().is_empty(), "{row}");
        for key in ["create_secret", "pinned_secret"] {
            assert!(row["current"]["attributes"].get(key).is_none(), "{row}");
            assert!(row["explicit"]["children"].get(key).is_none(), "{row}");
        }
        let plan = scenario.success(&["plan", "."]);
        assert_eq!(plan.status.code(), Some(0), "{}", text(&plan));
        assert!(text(&plan).contains("No changes"), "{}", text(&plan));
    }
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider_before);
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_r1_plan_rejects_authored_create_only_removal() {
    let scenario = Scenario::applied("create_only");
    scenario.edit();
    let state = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();

    for args in [
        vec!["plan", "."],
        vec!["plan", "--json", "."],
        vec!["plan", "--out", "rejected.plan.json", "."],
    ] {
        assert_removal_error(&scenario.carina(&args), "replacement_key", true);
    }

    assert!(!scenario.project.join("rejected.plan.json").exists());
    assert_eq!(fs::read(&scenario.state).unwrap(), state);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_undeclared_stale_attribute_is_not_a_removal() {
    let scenario = Scenario::applied("provider_default");
    let mut state = read_json(&scenario.state);
    state["resources"][0]["current"]["attributes"]["dropped_attr"] = json!("old");
    state["resources"][0]["explicit"]["children"]["dropped_attr"] = json!({ "kind": "leaf" });
    fs::write(&scenario.state, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    let mut provider = read_json(&scenario.provider_state);
    provider["states"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap()["dropped_attr"] = json!("old");
    fs::write(
        &scenario.provider_state,
        serde_json::to_vec_pretty(&provider).unwrap(),
    )
    .unwrap();
    let state_before = fs::read(&scenario.state).unwrap();
    let provider_before = fs::read(&scenario.provider_state).unwrap();

    let plan = scenario.success(&["plan", "."]);
    assert_eq!(plan.status.code(), Some(0), "{}", text(&plan));
    assert!(text(&plan).contains("No changes"), "{}", text(&plan));
    assert_eq!(fs::read(&scenario.state).unwrap(), state_before);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider_before);

    let apply = scenario.success(&["apply", "--auto-approve", "."]);
    assert!(
        text(&apply).contains("No changes needed"),
        "{}",
        text(&apply)
    );
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider_before);
    assert_eq!(scenario.provider_attributes()["dropped_attr"], "old");
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_reports_both_resources_in_one_plan() {
    let scenario = Scenario::applied("two_resources");
    scenario.edit();
    let state = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();
    let single = scenario.carina(&["plan", "."]);
    assert_removal_error(&single, "replacement_key", true);
    assert_eq!(single.status.code(), Some(1), "{}", text(&single));

    fs::copy(
        scenario.project.join("second.crn.v2"),
        scenario.project.join("second.crn"),
    )
    .unwrap();
    let both = scenario.carina(&["plan", "."]);
    assert_eq!(both.status.code(), single.status.code(), "{}", text(&both));
    let message = text(&both);
    let errors: Vec<_> = message
        .lines()
        .filter(|line| line.contains("cannot remove attribute"))
        .collect();
    assert_eq!(errors.len(), 2, "{message}");
    for binding in ["r", "s"] {
        let expected = format!(
            "mock.test.resource.{binding}: cannot remove attribute 'replacement_key': it is create-only; put the line back, or the resource must be replaced"
        );
        assert!(
            errors.iter().any(|line| line.contains(&expected)),
            "{message}"
        );
    }
    assert_eq!(fs::read(&scenario.state).unwrap(), state);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_legacy_row_refreshed_before_line_removal_reports_error() {
    let scenario = Scenario::applied_legacy_create_only();
    let provider = fs::read(&scenario.provider_state).unwrap();

    scenario.success(&["state", "refresh", "."]);
    assert!(
        scenario.stored_row()["explicit"]["children"]
            .get("replacement_key")
            .is_some(),
        "{}",
        scenario.stored_row()
    );
    let refreshed = fs::read(&scenario.state).unwrap();
    scenario.edit();
    let rejected = scenario.carina(&["plan", "."]);
    assert_removal_error(&rejected, "replacement_key", true);
    assert_eq!(rejected.status.code(), Some(1), "{}", text(&rejected));
    assert_eq!(fs::read(&scenario.state).unwrap(), refreshed);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    assert_eq!(scenario.provider_attributes()["replacement_key"], "a");
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_legacy_row_line_removed_before_refresh_stays_clean() {
    let scenario = Scenario::applied_legacy_create_only();
    scenario.edit();
    let before = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();

    let clean = scenario.success(&["plan", "."]);
    assert!(text(&clean).contains("No changes"), "{}", text(&clean));
    assert_eq!(fs::read(&scenario.state).unwrap(), before);
    assert!(scenario.stored_row().get("explicit").is_none());

    scenario.success(&["state", "refresh", "."]);
    let row = scenario.stored_row();
    assert!(row["explicit"]["children"].get("name").is_some(), "{row}");
    assert!(
        row["explicit"]["children"].get("replacement_key").is_none(),
        "{row}"
    );
    let refreshed = fs::read(&scenario.state).unwrap();
    let clean = scenario.success(&["plan", "."]);
    assert!(text(&clean).contains("No changes"), "{}", text(&clean));
    assert_eq!(fs::read(&scenario.state).unwrap(), refreshed);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    assert_eq!(scenario.provider_attributes()["replacement_key"], "a");
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_r1b_comment_change_cannot_hide_create_only_removal() {
    let scenario = Scenario::applied("create_only_with_comment");
    scenario.edit();
    let state = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();

    assert_removal_error(&scenario.carina(&["plan", "."]), "replacement_key", true);
    assert_removal_error(
        &scenario.carina(&["apply", "--auto-approve", "."]),
        "replacement_key",
        true,
    );

    assert_eq!(fs::read(&scenario.state).unwrap(), state);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    assert_eq!(scenario.provider_attributes()["comment"], "old");
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_deferred_for_collects_same_plan_errors_as_ordinary_route() {
    let scenario = Scenario::applied("deferred_for");
    scenario.edit();
    let state = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();

    let ordinary = scenario.carina(&["plan", "."]);
    fs::copy(
        scenario.project.join("deferred.crn.pending"),
        scenario.project.join("deferred.crn"),
    )
    .unwrap();
    let deferred = scenario.carina(&["plan", "."]);
    assert_removal_error(&ordinary, "replacement_key", true);
    assert_eq!(ordinary.status.code(), Some(1), "{}", text(&ordinary));
    assert_eq!(
        deferred.status.code(),
        ordinary.status.code(),
        "{}",
        text(&deferred)
    );
    assert!(
        !text(&deferred).contains("Cannot plan attribute removal"),
        "deferred-for route must collect plan errors:\n{}",
        text(&deferred)
    );
    let error_lines = |output: &Output| {
        let mut lines = text(output)
            .lines()
            .filter(|line| line.contains("put the line back") || line.contains("prevent_destroy"))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lines.sort();
        lines
    };
    let ordinary_errors = error_lines(&ordinary);
    assert_eq!(ordinary_errors.len(), 2, "{}", text(&ordinary));
    assert!(
        ordinary_errors.iter().any(|line| line.contains("guarded")),
        "{}",
        text(&ordinary)
    );

    assert_eq!(
        error_lines(&deferred),
        ordinary_errors,
        "{}",
        text(&deferred)
    );
    assert_eq!(fs::read(&scenario.state).unwrap(), state);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_apply_rejects_under_lock_without_mutation() {
    let scenario = Scenario::applied("create_only");
    scenario.edit();
    let state = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();

    let plan = scenario.carina(&["plan", "."]);
    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    assert_removal_error(&apply, "replacement_key", true);
    assert_removal_error(&plan, "replacement_key", true);
    assert!(text(&apply).contains("Lock acquired"), "{}", text(&apply));
    let plan_error = text(&plan);
    let apply_error = text(&apply);
    let plan_error = plan_error
        .lines()
        .find(|line| line.contains("put the line back"))
        .unwrap();
    assert!(
        apply_error.lines().any(|line| line == plan_error),
        "{apply_error}"
    );

    assert_eq!(fs::read(&scenario.state).unwrap(), state);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    scenario.assert_no_mutations();

    // A rejected apply must release its lock and allow recovery.
    fs::copy(
        scenario.project.join("main.crn.original"),
        scenario.project.join("main.crn"),
    )
    .unwrap();
    scenario.success(&["apply", "--auto-approve", "."]);
}

#[test]
fn non_removable_removal_o1_provider_default_stays_clean_before_and_after_refresh() {
    let scenario = Scenario::applied("provider_default");
    let mut provider = read_json(&scenario.provider_state);
    let attributes = provider["states"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap();
    attributes["replacement_key"] = json!("provider-default");
    fs::write(
        &scenario.provider_state,
        serde_json::to_vec_pretty(&provider).unwrap(),
    )
    .unwrap();

    let before = scenario.success(&["plan", "."]);
    assert!(text(&before).contains("No changes"), "{}", text(&before));
    assert!(
        scenario.stored_row()["current"]["attributes"]
            .get("replacement_key")
            .is_none()
    );
    assert!(
        scenario.stored_row()["explicit"]["children"]
            .get("replacement_key")
            .is_none()
    );

    scenario.success(&["state", "refresh", "."]);
    assert_eq!(
        scenario.stored_row()["current"]["attributes"]["replacement_key"],
        "provider-default"
    );
    assert!(
        scenario.stored_row()["explicit"]["children"]
            .get("replacement_key")
            .is_none()
    );
    let after = scenario.success(&["plan", "."]);
    assert!(text(&after).contains("No changes"), "{}", text(&after));
    assert_eq!(
        scenario.provider_attributes()["replacement_key"],
        "provider-default"
    );
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_o2_replacement_keeps_removed_value_in_plan() {
    let scenario = Scenario::applied("replacement");
    scenario.edit();

    let plan = scenario.success(&["plan", "."]);
    let message = text(&plan);
    assert!(message.contains("-/+"), "{message}");
    assert!(message.contains("(must be replaced)"), "{message}");
    assert!(
        message.contains("replacement_key: 'a' → (removed)"),
        "{message}"
    );

    scenario.success(&["apply", "--auto-approve", "."]);
    assert_eq!(scenario.provider_attributes()["name"], "r2");
    assert!(
        scenario
            .provider_attributes()
            .get("replacement_key")
            .is_none()
    );
    let clean = scenario.success(&["plan", "."]);
    assert!(text(&clean).contains("No changes"), "{}", text(&clean));
}

#[test]
fn non_removable_removal_mutable_attribute_has_no_replacement_advice() {
    let scenario = Scenario::applied("mutable");
    scenario.edit();
    let state = fs::read(&scenario.state).unwrap();
    let provider = fs::read(&scenario.provider_state).unwrap();

    assert_removal_error(
        &scenario.carina(&["plan", "."]),
        "non_removable_value",
        false,
    );
    assert_removal_error(
        &scenario.carina(&["apply", "--auto-approve", "."]),
        "non_removable_value",
        false,
    );
    assert_eq!(fs::read(&scenario.state).unwrap(), state);
    assert_eq!(fs::read(&scenario.provider_state).unwrap(), provider);
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_mutable_value_can_still_change() {
    let scenario = Scenario::applied("mutable");
    fs::write(
        scenario.project.join("main.crn"),
        "let r = mock.test.resource { name = \"r\" non_removable_value = \"b\" comment = \"old\" }\n",
    ).unwrap();
    let plan = scenario.success(&["plan", "."]);
    assert!(!text(&plan).contains("must be replaced"), "{}", text(&plan));
    scenario.success(&["apply", "--auto-approve", "."]);
    assert_eq!(scenario.provider_attributes()["non_removable_value"], "b");
}

#[test]
fn non_removable_removal_removable_attribute_updates_normally() {
    let scenario = Scenario::applied("removable");
    scenario.edit();

    let plan = scenario.success(&["plan", "."]);
    assert!(
        text(&plan).contains("comment: 'old' → (removed)"),
        "{}",
        text(&plan)
    );
    scenario.success(&["apply", "--auto-approve", "."]);
    assert!(scenario.provider_attributes().get("comment").is_none());
}

#[test]
fn non_removable_removal_r3_required_attribute_keeps_existing_error() {
    let scenario = Scenario::applied("create_only");
    fs::write(
        scenario.project.join("main.crn"),
        "let r = mock.test.resource {}\n",
    )
    .unwrap();
    let plan = scenario.carina(&["plan", "."]);
    assert!(!plan.status.success(), "{}", text(&plan));
    assert!(
        text(&plan).contains("Required attribute 'name' is missing"),
        "{}",
        text(&plan)
    );
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_r6_ignored_unwritten_attribute_keeps_existing_error() {
    let scenario = Scenario::applied("provider_default");
    fs::write(
        scenario.project.join("main.crn"),
        "let r = mock.test.resource {\n  name = \"r\"\n  directives { ignore_changes = [replacement_key] }\n}\n",
    ).unwrap();
    let plan = scenario.carina(&["plan", "."]);
    assert!(!plan.status.success(), "{}", text(&plan));
    assert!(text(&plan).contains("ignore_changes"), "{}", text(&plan));
    assert!(text(&plan).contains("replacement_key"), "{}", text(&plan));
    assert!(
        text(&plan).contains("is not written in this resource block"),
        "{}",
        text(&plan)
    );
    scenario.assert_no_mutations();
}

#[test]
fn non_removable_removal_r7_unapplied_resource_is_plain_create() {
    let scenario = Scenario::new("create_only");
    scenario.edit();
    let plan = scenario.success(&["plan", "."]);
    assert!(text(&plan).contains("1 to add"), "{}", text(&plan));
    scenario.success(&["apply", "--auto-approve", "."]);
}

#[test]
fn non_removable_removal_validate_has_no_previous_authoring_state() {
    let scenario = Scenario::applied("create_only");
    scenario.edit();
    scenario.success(&["validate", "."]);
    scenario.assert_no_mutations();
}
