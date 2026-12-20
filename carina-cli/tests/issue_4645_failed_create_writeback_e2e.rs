//! carina#4645: failed creates with resource references preserve completed and skipped state rows.

use std::fs;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const REFERENCING_CREATE: &str = r#"let parent = mock.test.resource {
  name = "parent"
}

let child = mock.test.resource {
  name    = "child"
  comment = parent.identifier
}

let sibling = mock.test.resource {
  name = "sibling"
}
"#;

const REPLACEMENT_SEED: &str = r#"let y = mock.test.resource {
  name = "y1"
}

let z = mock.test.resource {
  name    = "z"
  comment = y.identifier
}

let w = mock.test.resource {
  name = "w"
}
"#;

const REPLACEMENT_UPDATE: &str = r#"let y = mock.test.resource {
  name = "y2"
}

let z = mock.test.resource {
  name    = "z"
  comment = y.identifier
}

let w = mock.test.resource {
  name = "w"
  comment = "c2"
}
"#;

struct Scenario {
    project: TempDir,
}

impl Scenario {
    fn new(resources: &str, exports: &str) -> Self {
        let scenario = Self {
            project: tempfile::tempdir().expect("create temporary project"),
        };
        for (file, contents) in [
            (
                "backend.crn",
                "backend local { path = \"carina.state.json\" }\n",
            ),
            ("providers.crn", "provider mock {}\n"),
            ("main.crn", resources),
            ("exports.crn", exports),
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

    fn seed_pending_creates(&self) {
        let output = self.apply(false, &[("CARINA_MOCK_CREATE_MODE", "pending")]);
        let text = assert_failed_apply_saved_state(&output);
        assert!(
            text.contains("Create mock.test.resource child - dependency 'parent' failed"),
            "{text}"
        );
        let state = self.state();
        assert_eq!(rows(&state).len(), 2, "{state:#}");
        for identity in ["parent", "sibling"] {
            assert_eq!(current(&state, identity)["kind"], "create_in_flight");
        }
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

fn assert_failed_apply_saved_state(output: &Output) -> String {
    let text = render(output);
    assert!(
        !output.status.success(),
        "apply unexpectedly succeeded:\n{text}"
    );
    assert!(text.contains("State saved"), "{text}");
    for error in ["cannot serialize", "Failed to encode state"] {
        assert!(!text.contains(error), "{text}");
    }
    text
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

fn failed_child_create(create_mode: &str, expected_error: &str) -> Value {
    let scenario = Scenario::new(
        REFERENCING_CREATE,
        "exports {\n  parent_identifier: String = parent.identifier\n}\n",
    );
    scenario.seed_pending_creates();

    let output = scenario.apply(
        false,
        &[
            ("CARINA_MOCK_CREATE_MODE", create_mode),
            ("CARINA_MOCK_RESUME_MODE", "resumed"),
        ],
    );
    let text = assert_failed_apply_saved_state(&output);
    for expected in [
        "✓ Resume create mock.test.resource parent",
        "✓ Resume create mock.test.resource sibling",
        "✗ Create mock.test.resource child",
        expected_error,
    ] {
        assert!(text.contains(expected), "missing {expected}:\n{text}");
    }

    let state = scenario.state();
    assert_eq!(rows(&state).len(), 3, "{state:#}");
    for (identity, identifier) in [("parent", "parent-id"), ("sibling", "sibling-id")] {
        let completed = current(&state, identity);
        assert_eq!(completed["kind"], "applied", "{state:#}");
        assert_eq!(
            completed["attributes"]["identifier"], identifier,
            "{state:#}"
        );
    }
    assert_eq!(
        state["exports"]["parent_identifier"],
        current(&state, "parent")["attributes"]["identifier"],
        "{state:#}"
    );
    state
}

#[test]
fn in_flight_child_keeps_completed_resources_on_live_apply() {
    let state = failed_child_create("pending", "builtin mock create remains in progress");
    assert_eq!(
        current(&state, "child")["kind"],
        "create_in_flight",
        "{state:#}"
    );
}

#[test]
fn identifier_reported_child_keeps_resolved_reference_on_live_apply() {
    let state = failed_child_create(
        "identifier_reported",
        "builtin mock failed after creating the resource",
    );
    let child = current(&state, "child");
    assert_eq!(child["kind"], "applied", "{state:#}");
    let parent_identifier = current(&state, "parent")["attributes"]["identifier"]
        .as_str()
        .expect("completed parent's identifier must be a concrete string");
    assert_eq!(
        child["attributes"]["comment"], parent_identifier,
        "{state:#}"
    );
}

fn failed_replacement(saved: bool) {
    let scenario = Scenario::new(
        REPLACEMENT_SEED,
        "exports {\n  w_identifier: String = w.identifier\n}\n",
    );
    assert_success("seed apply", &scenario.apply(false, &[]));
    let before = scenario.state();
    let old_identifier = current(&before, "y")["attributes"]["identifier"]
        .as_str()
        .expect("seed identifier must be a concrete string");
    assert_eq!(
        current(&before, "z")["attributes"]["comment"],
        old_identifier
    );
    fs::write(scenario.project.path().join("main.crn"), REPLACEMENT_UPDATE)
        .expect("write replacement configuration");

    let output = scenario.apply(saved, &[("CARINA_MOCK_CREATE_FAIL_FOR", "test.resource.y")]);
    let text = assert_failed_apply_saved_state(&output);
    for expected in [
        "✓ Update mock.test.resource w",
        "✗ Create mock.test.resource y",
        "CARINA_MOCK_CREATE_FAIL_FOR requested create failure for test.resource.y",
        "Update mock.test.resource z - dependency 'y' failed",
        "Delete mock.test.resource y - dependency 'z' failed",
    ] {
        assert!(text.contains(expected), "missing {expected}:\n{text}");
    }

    let state = scenario.state();
    assert_eq!(rows(&state).len(), 3, "{state:#}");
    for identity in ["w", "z", "y"] {
        assert_eq!(current(&state, identity)["kind"], "applied", "{state:#}");
    }
    assert_eq!(
        current(&state, "w")["attributes"]["comment"],
        "c2",
        "{state:#}"
    );
    assert_eq!(
        current(&state, "y")["attributes"]["name"],
        "y1",
        "{state:#}"
    );
    assert_eq!(
        current(&state, "z")["attributes"]["comment"],
        old_identifier
    );
    for identity in ["y", "z"] {
        assert_eq!(
            current(&state, identity),
            current(&before, identity),
            "{state:#}"
        );
    }
    assert_eq!(
        state["exports"]["w_identifier"],
        current(&state, "w")["attributes"]["identifier"],
        "{state:#}"
    );
}

#[test]
fn failed_replacement_keeps_skipped_referrer_on_live_apply() {
    failed_replacement(false);
}

#[test]
fn failed_replacement_keeps_skipped_referrer_on_saved_plan_apply() {
    failed_replacement(true);
}
