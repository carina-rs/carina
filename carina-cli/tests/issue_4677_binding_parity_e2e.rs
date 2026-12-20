//! Post-observation bindings use provider observations and accepted state.
//! Unaccepted configured values cannot supply exports (carina#4703).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    source: String,
}

impl Scenario {
    fn new(fixture: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_owned();
        let source = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/issue_4677_binding_parity")
                .join(fixture)
                .join("main.crn"),
        )
        .unwrap();
        fs::write(
            project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        fs::write(project.join("providers.crn"), "provider mock {}\n").unwrap();
        let scenario = Self {
            _temp: temp,
            project,
            source,
        };
        scenario.write(&scenario.source);
        success(&scenario.run(&["init", "."], None));
        scenario
    }

    fn write(&self, source: &str) {
        fs::write(self.project.join("main.crn"), source).unwrap();
    }

    fn run(&self, args: &[&str], failure: Option<&str>) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        if let Some(key) = failure {
            command.env(key, "test.resource.r");
        }
        let output = command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-provider-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .args(args)
            .output()
            .unwrap();
        eprintln!(
            "MEASURE {} ({})\n{}",
            args.join(" "),
            output.status,
            render(&output)
        );
        output
    }

    fn apply(&self) -> Output {
        self.run(&["apply", "--auto-approve", "."], None)
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.project.join("carina.state.json")).unwrap()).unwrap()
    }

    fn assert_exports(&self, expected: Value) {
        let state = self.state();
        eprintln!("MEASURE state={state:#}");
        let empty = json!({});
        assert_eq!(
            state.get("exports").unwrap_or(&empty),
            &expected,
            "{state:#}"
        );
    }

    fn seed_nested(&self, literal_export: bool) {
        let seed = if literal_export {
            self.source
                .replace("r.oidc_config.client_secret", "\"cs-1\"")
        } else {
            self.source.split("exports {").next().unwrap().to_owned()
        };
        self.write(&seed);
        success(&self.apply());
        self.write(&self.source);
        fs::write(self.project.join("operations.log"), "").unwrap();
    }

    fn assert_no_writes(&self) {
        let operations = fs::read_to_string(self.project.join("operations.log")).unwrap();
        for action in ["create ", "update ", "delete "] {
            assert!(!operations.contains(action), "{operations}");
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

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}\n{}",
        output.status,
        render(output)
    );
}

fn unwritten(output: &Output, exports: &[&str]) {
    let text = render(output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("State saved"), "{text}");
    assert!(!text.contains("Apply complete!"), "{text}");
    for export in exports {
        assert!(
            text.contains(&format!("! export {export} not written")),
            "{text}",
        );
    }
}

#[test]
fn nested_write_only_export_first_apply_exports_accepted_state_value() {
    let scenario = Scenario::new("nested");
    let output = scenario.apply();
    success(&output);
    assert!(render(&output).contains("Apply complete! 1 changes applied."));
    scenario.assert_exports(json!({"cs": "cs-1"}));
}

#[test]
fn nested_write_only_export_no_op_apply_preserves_prior_export_without_writeback() {
    let scenario = Scenario::new("nested");
    scenario.seed_nested(true);
    let output = scenario.apply();
    success(&output);
    assert!(render(&output).contains("No changes needed."));
    scenario.assert_exports(json!({"cs": "cs-1"}));
    scenario.assert_no_writes();
}

#[test]
fn nested_write_only_export_state_refresh_exports_accepted_state_value() {
    let scenario = Scenario::new("nested");
    scenario.seed_nested(true);
    let output = scenario.run(&["state", "refresh", "."], None);
    success(&output);
    scenario.assert_exports(json!({"cs": "cs-1"}));
    scenario.assert_no_writes();
}

#[test]
fn nested_write_only_export_exports_only_apply_exports_accepted_state_value() {
    let scenario = Scenario::new("nested");
    scenario.seed_nested(false);
    let output = scenario.apply();
    success(&output);
    assert!(render(&output).contains("Exports updated"));
    scenario.assert_exports(json!({"cs": "cs-1"}));
    scenario.assert_no_writes();
}

#[test]
fn nested_write_only_export_failed_update_keeps_accepted_state_value() {
    let scenario = Scenario::new("nested");
    scenario.seed_nested(true);
    let before = scenario.state()["resources"][0]["current"]["nested_write_only"].clone();
    assert!(!before.as_object().unwrap().is_empty());
    scenario.write(&scenario.source.replace("cs-1", "cs-2"));

    let output = scenario.run(
        &["apply", "--auto-approve", "."],
        Some("CARINA_MOCK_UPDATE_FAIL_FOR"),
    );

    let text = render(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("CARINA_MOCK_UPDATE_FAIL_FOR requested update failure"),
        "{text}",
    );
    assert!(text.contains("State saved"), "{text}");
    assert!(!text.contains("export cs not written"), "{text}");
    scenario.assert_exports(json!({"cs": "cs-1"}));
    assert_eq!(
        scenario.state()["resources"][0]["current"]["nested_write_only"],
        before,
    );
}

#[test]
fn create_failure_leaves_unobserved_exports_unwritten() {
    let scenario = Scenario::new("create_failure");
    let output = scenario.run(
        &["apply", "--auto-approve", "."],
        Some("CARINA_MOCK_CREATE_FAIL_FOR"),
    );
    let text = render(&output);
    unwritten(&output, &["rname", "rcomment"]);
    assert!(
        text.contains("CARINA_MOCK_CREATE_FAIL_FOR requested create failure"),
        "{text}"
    );
    assert!(
        text.contains("Apply failed. 0 succeeded, 1 failed, 2 exports not written"),
        "{text}"
    );
    scenario.assert_exports(json!({}));
    assert_eq!(scenario.state()["resources"], json!([]));
}

#[test]
fn update_failure_exports_provider_read_back_values() {
    let scenario = Scenario::new("update_failure");
    scenario.write(&scenario.source.replace("desired-update", "old-update"));
    success(&scenario.apply());
    scenario.write(&scenario.source);
    let output = scenario.run(
        &["apply", "--auto-approve", "."],
        Some("CARINA_MOCK_UPDATE_FAIL_FOR"),
    );
    let text = render(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("CARINA_MOCK_UPDATE_FAIL_FOR requested update failure"),
        "{text}"
    );
    assert!(
        text.contains("Apply failed. 0 succeeded, 1 failed."),
        "{text}"
    );
    assert!(!text.contains("not written"), "{text}");
    scenario.assert_exports(json!({"rcomment": "old-update"}));
    assert_eq!(
        scenario.state()["resources"][0]["current"]["attributes"]["comment"],
        "old-update"
    );
}

#[test]
fn state_refresh_before_create_leaves_exports_unwritten() {
    let scenario = Scenario::new("refresh_absent");
    // Refresh returns early for an empty state. An unrelated existing resource
    // reaches export resolution while r itself has never been created.
    scenario.write(scenario.source.split("let r =").next().unwrap());
    success(&scenario.apply());
    scenario.write(&scenario.source);
    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let output = scenario.run(&["state", "refresh", "."], None);
    unwritten(&output, &["rname", "rcomment"]);
    scenario.assert_exports(json!({}));
    let state = scenario.state();
    assert_eq!(state["resources"].as_array().unwrap().len(), 1, "{state:#}");
    assert_eq!(state["resources"][0]["binding"], "seed", "{state:#}");
    scenario.assert_no_writes();
}
