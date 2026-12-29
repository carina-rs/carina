//! Empty struct values must not panic during state writeback (carina#4925).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

const EMPTY_STRUCT: &str = "{}";
const EMPTY_LIST_STRUCT: &str = "{ transitions = [] }";
const SEED_STRUCT: &str = "{ transitions = [{ storage_class = 'x' }] }";
const APPLY: &[&str] = &["apply", "--auto-approve", "."];
const REFRESH: &[&str] = &["state", "refresh", "."];

struct Scenario {
    project: TempDir,
    state: PathBuf,
    mock_state: PathBuf,
}

impl Scenario {
    fn seeded(configured: &str, provider: Value, ignore_changes: bool) -> Self {
        let project = tempfile::tempdir().expect("create temporary project");
        fs::write(project.path().join("providers.crn"), "provider mock {}\n")
            .expect("write provider configuration");
        fs::write(
            project.path().join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .expect("write backend configuration");
        let scenario = Self {
            state: project.path().join("carina.state.json"),
            mock_state: project.path().join("mock-provider-state.json"),
            project,
        };
        scenario.write_configuration("one", SEED_STRUCT, false);
        scenario.success(&["init", "."]);
        scenario.success(APPLY);
        scenario.assert_comments("one");

        let mut mock = read_json(&scenario.mock_state);
        let states = mock["states"]
            .as_object_mut()
            .expect("mock resource states");
        assert_eq!(states.len(), 1, "seed must create one mock resource");
        let attributes = states
            .values_mut()
            .next()
            .expect("mock resource attributes");
        assert_eq!(
            attributes["lifecycle_configuration"],
            json!({ "transitions": [{ "storage_class": "x" }] }),
            "seed must contain a non-empty struct",
        );
        attributes["lifecycle_configuration"] = provider;
        fs::write(
            &scenario.mock_state,
            serde_json::to_vec_pretty(&mock).expect("serialize mock state"),
        )
        .expect("write provider lifecycle value");
        scenario.write_configuration("one", configured, ignore_changes);
        scenario
    }

    fn write_configuration(&self, comment: &str, lifecycle: &str, ignore_changes: bool) {
        let directives = if ignore_changes {
            "directives { ignore_changes = [lifecycle_configuration] }"
        } else {
            ""
        };
        fs::write(
            self.project.path().join("main.crn"),
            format!(
                "let r = mock.test.resource {{\n\
                   name = 'empty-struct'\n\
                   comment = '{comment}'\n\
                   lifecycle_configuration = {lifecycle}\n\
                   {directives}\n\
                 }}\n"
            ),
        )
        .expect("write resource configuration");
    }

    fn run(&self, args: &[&str], update_fails: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(self.project.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .args(args);
        if update_fails {
            command.env("CARINA_MOCK_UPDATE_FAIL_FOR", "*");
        }
        let output = command.output().expect("run carina");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("panicked"),
            "carina {args:?} must not panic:\n{}",
            output_text(&output),
        );
        output
    }

    fn success(&self, args: &[&str]) {
        let output = self.run(args, false);
        assert_eq!(
            output.status.code(),
            Some(0),
            "carina {args:?} must exit 0:\n{}",
            output_text(&output),
        );
        self.assert_unlocked();
    }

    fn assert_unlocked(&self) {
        let lock = self.state.with_extension("lock");
        assert!(!lock.exists(), "state lock remains at {}", lock.display());
    }

    fn assert_state_comment(&self, comment: &str) {
        let state = read_json(&self.state);
        let rows = state["resources"].as_array().expect("state resource rows");
        assert_eq!(rows.len(), 1, "state must contain one resource row");
        assert_eq!(rows[0]["identity"], "r");
        assert_eq!(rows[0]["current"]["attributes"]["comment"], comment);
    }

    fn assert_comments(&self, comment: &str) {
        self.assert_state_comment(comment);
        let mock = read_json(&self.mock_state);
        let states = mock["states"].as_object().expect("mock resource states");
        assert_eq!(states.len(), 1, "mock must contain one resource");
        let attributes = states.values().next().expect("mock resource attributes");
        assert_eq!(attributes["comment"], comment);
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read state file")).expect("parse state JSON")
}

fn output_text(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_refresh(configured: &str, provider: Value) {
    let scenario = Scenario::seeded(configured, provider, false);
    scenario.success(REFRESH);
    scenario.success(REFRESH);
    scenario.success(&["plan", "."]);
}

fn assert_apply(configured: &str, provider: Value, ignore_changes: bool) {
    let scenario = Scenario::seeded(configured, provider, ignore_changes);
    scenario.write_configuration("two", configured, ignore_changes);
    scenario.success(APPLY);
    scenario.assert_comments("two");
    scenario.success(APPLY);
    scenario.assert_comments("two");
    scenario.success(REFRESH);
    scenario.assert_comments("two");
}

fn assert_failed_update(configured: &str, provider: Value) {
    let scenario = Scenario::seeded(configured, provider, false);
    scenario.write_configuration("two", configured, false);
    let output = scenario.run(APPLY, true);
    assert_eq!(
        output.status.code(),
        Some(1),
        "failed update must exit 1:\n{}",
        output_text(&output),
    );
    assert!(
        output_text(&output).contains("CARINA_MOCK_UPDATE_FAIL_FOR requested update failure"),
        "apply must reach the injected provider failure:\n{}",
        output_text(&output),
    );
    scenario.assert_state_comment("one");
    scenario.assert_unlocked();

    scenario.success(APPLY);
    scenario.assert_comments("two");
}

#[test]
fn refresh_empty_struct_with_empty_provider_struct() {
    assert_refresh(EMPTY_STRUCT, json!({}));
}

#[test]
fn refresh_empty_struct_with_provider_empty_list() {
    assert_refresh(EMPTY_STRUCT, json!({ "transitions": [] }));
}

#[test]
fn refresh_empty_list_with_empty_provider_struct() {
    assert_refresh(EMPTY_LIST_STRUCT, json!({}));
}

#[test]
fn apply_empty_struct_with_empty_provider_struct() {
    assert_apply(EMPTY_STRUCT, json!({}), false);
}

#[test]
fn apply_empty_struct_with_provider_empty_list() {
    assert_apply(EMPTY_STRUCT, json!({ "transitions": [] }), false);
}

#[test]
fn apply_empty_list_with_empty_provider_struct() {
    assert_apply(EMPTY_LIST_STRUCT, json!({}), false);
}

#[test]
fn apply_ignored_empty_struct_with_empty_provider_struct() {
    assert_apply(EMPTY_STRUCT, json!({}), true);
}

#[test]
fn apply_ignored_empty_struct_with_provider_empty_list() {
    assert_apply(EMPTY_STRUCT, json!({ "transitions": [] }), true);
}

#[test]
fn apply_ignored_empty_list_with_empty_provider_struct() {
    assert_apply(EMPTY_LIST_STRUCT, json!({}), true);
}

#[test]
fn failed_update_empty_struct_with_empty_provider_struct() {
    assert_failed_update(EMPTY_STRUCT, json!({}));
}

#[test]
fn failed_update_empty_struct_with_provider_empty_list() {
    assert_failed_update(EMPTY_STRUCT, json!({ "transitions": [] }));
}

#[test]
fn failed_update_empty_list_with_empty_provider_struct() {
    assert_failed_update(EMPTY_LIST_STRUCT, json!({}));
}
