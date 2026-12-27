//! carina#4881: one row's release failure must preserve completed provider changes.

use std::fs;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const ATTRIBUTE: &str = "target_group_attributes";
const TARGET: &str = "mock.test.keyed_partial_update_list.target";

const SEED: &str = r#"let target = mock.test.keyed_partial_update_list {
  name = "target"

  target_group_attribute {
    key   = "a"
    value = "1"
  }
  target_group_attribute {
    key   = "b"
    value = "2"
  }
}

let sibling = mock.test.resource {
  name    = "sibling"
  comment = "before"
}

let gone = mock.test.resource {
  name = "gone"
}
"#;

const UPDATE: &str = r#"let target = mock.test.keyed_partial_update_list {
  name = "target"

  target_group_attribute {
    key   = "a"
    value = "10"
  }
}

let sibling = mock.test.resource {
  name    = "sibling"
  comment = "after"
}
"#;

struct Scenario {
    project: TempDir,
}

impl Scenario {
    fn new() -> Self {
        let scenario = Self {
            project: tempfile::tempdir().expect("create temporary project"),
        };
        for (file, contents) in [
            (
                "backend.crn",
                "backend local { path = \"carina.state.json\" }\n",
            ),
            ("providers.crn", "provider mock {}\n"),
            ("main.crn", SEED),
        ] {
            fs::write(scenario.project.path().join(file), contents)
                .expect("write test configuration");
        }
        assert_success("carina init", &scenario.run(&["init", "."]));
        scenario
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(self.project.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.path().join("mock-provider-state.json"),
            )
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run carina")
    }

    fn apply(&self, saved: bool, modes: &[(&str, &str)]) -> Output {
        if saved {
            assert_success(
                "carina plan",
                &self.run(&["plan", "--out", "change.plan.json", "."]),
            );
        }
        self.command(&[
            "apply",
            "--auto-approve",
            if saved { "change.plan.json" } else { "." },
        ])
        .envs(modes.iter().copied())
        .output()
        .expect("run carina apply")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.project.path().join("carina.state.json")).expect("read local state"),
        )
        .expect("decode local state")
    }
}

fn render(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_success(label: &str, output: &Output) {
    assert!(output.status.success(), "{label}:\n{}", render(output));
}

fn rows(state: &Value) -> &[Value] {
    state["resources"]
        .as_array()
        .expect("state resources must be an array")
}

fn current<'a>(state: &'a Value, identity: &str) -> &'a Value {
    &rows(state)
        .iter()
        .find(|row| row["identity"] == identity)
        .unwrap_or_else(|| panic!("missing resource {identity}: {state:#}"))["current"]
}

fn row_failure_preserves_completed_changes(saved: bool) {
    let scenario = Scenario::new();
    assert_success("seed apply", &scenario.apply(false, &[]));
    fs::write(scenario.project.path().join("main.crn"), UPDATE)
        .expect("write updated configuration");

    let output = scenario.apply(
        saved,
        &[
            ("CARINA_MOCK_PARTIAL_UPDATE_FOR", TARGET),
            ("CARINA_MOCK_PARTIAL_UPDATE_MISSING", ATTRIBUTE),
        ],
    );
    let text = render(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let expected = format!(
        "cannot release keyed list entries for {TARGET}.{ATTRIBUTE}: stored list is missing"
    );
    assert!(text.contains(&expected), "missing release error:\n{text}");

    let state = scenario.state();
    assert_eq!(
        current(&state, "sibling")["attributes"]["comment"],
        "after",
        "{state:#}"
    );
    assert!(
        !rows(&state).iter().any(|row| row["identity"] == "gone"),
        "deleted resource must not remain in state: {state:#}"
    );
    assert_eq!(rows(&state).len(), 2, "{state:#}");

    let target = current(&state, "target");
    assert_eq!(target["kind"], "applied", "{state:#}");
    assert_eq!(
        target["partial_read"]["missing_attributes"],
        serde_json::json!([ATTRIBUTE]),
        "{state:#}"
    );
    assert_eq!(
        target["partial_read"]["pending"]["reason"]["kind"], "incomplete",
        "{state:#}"
    );
    assert_eq!(
        target["partial_read"]["pending"]["reason"]["detail"], "mock partial update",
        "{state:#}"
    );
    assert!(
        target["attributes"].get(ATTRIBUTE).is_none(),
        "updated partial row must not retain the old list: {state:#}"
    );
}

#[test]
fn row_failure_preserves_completed_changes_on_live_apply() {
    row_failure_preserves_completed_changes(false);
}

#[test]
fn row_failure_preserves_completed_changes_on_saved_plan_apply() {
    row_failure_preserves_completed_changes(true);
}
