//! Apply-time data-source reads must reach final state and export writeback.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const READ_VALUE: &str = "producer-apply-read-id";

struct Scenario {
    project: TempDir,
    mock_state: PathBuf,
    operation_log: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let project = tempfile::tempdir().expect("create temporary project");
        for (name, contents) in [
            ("providers.crn", "provider mock {}\n"),
            (
                "backend.crn",
                "backend local { path = \"carina.state.json\" }\n",
            ),
            (
                "main.crn",
                "let producer = mock.test.resource { name = \"producer\" }\n",
            ),
            (
                "data.crn",
                "let lookup = read mock.iam.Roles { name_regex = producer.identifier }\n",
            ),
            (
                "exports.crn",
                "exports { read_value: String = lookup.names[0] }\n",
            ),
            (
                "mock-provider-state.json",
                r#"{
  "version": 3,
  "states": {},
  "data_sources": {
    "iam.Roles.lookup": {
      "names_from_name_regex": true,
      "require_existing_match": true
    }
  }
}
"#,
            ),
        ] {
            fs::write(project.path().join(name), contents).expect("write project file");
        }
        let scenario = Self {
            mock_state: project.path().join("mock-provider-state.json"),
            operation_log: project.path().join("mock-operations.log"),
            project,
        };
        assert_success("carina init", &scenario.carina(&["init", "."]));
        scenario
    }

    fn carina(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(self.project.path())
            .env("NO_COLOR", "1")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env("CARINA_MOCK_IDENTIFIER_SUFFIX", "apply-read")
            .env_remove("CLICOLOR_FORCE")
            .args(args)
            .output()
            .expect("run carina")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.project.path().join("carina.state.json")).expect("read Carina state"),
        )
        .expect("parse Carina state")
    }

    fn operations(&self) -> String {
        fs::read_to_string(&self.operation_log).unwrap_or_default()
    }

    fn assert_resource_persisted(&self, state: &Value) {
        let resources = state["resources"].as_array().expect("state resources");
        assert_eq!(resources.len(), 1, "only the managed resource is persisted");
        let resource = &resources[0];
        assert_eq!(resource["identity"], "producer");
        assert_eq!(resource["resource_type"], "test.resource");
        assert_eq!(resource["current"]["kind"], "applied");
        assert!(
            !resource["current"]["identifier"]
                .as_str()
                .expect("provider identifier")
                .is_empty(),
        );
        assert_eq!(resource["current"]["attributes"]["identifier"], READ_VALUE);

        let operations = self.operations();
        let create = operations
            .find("create test.resource.producer")
            .expect("the provider must create the managed resource");
        let read = operations
            .find("read iam.Roles.lookup")
            .expect("the provider must read the data source during apply");
        assert!(
            create < read,
            "the read must follow its producer:\n{operations}"
        );
    }
}

fn assert_success(label: &str, output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn live_apply_persists_resource_and_exports_apply_time_read() {
    let scenario = Scenario::new();

    let apply = scenario.carina(&["apply", "--auto-approve", "--lock=false", "."]);
    assert_success("live apply", &apply);

    let state = scenario.state();
    scenario.assert_resource_persisted(&state);
    assert_eq!(
        state.pointer("/exports/read_value"),
        Some(&Value::String(READ_VALUE.into()))
    );
}

#[test]
fn saved_plan_apply_persists_resource_after_apply_time_read() {
    let scenario = Scenario::new();

    let plan = scenario.carina(&["plan", "--out", "apply-read.plan", "."]);
    assert_success("save plan", &plan);
    assert!(
        !scenario.operations().contains("read iam.Roles.lookup"),
        "the computed input must defer the data-source read until apply",
    );

    let apply = scenario.carina(&["apply", "--auto-approve", "--lock=false", "apply-read.plan"]);
    assert_success("saved-plan apply", &apply);
    scenario.assert_resource_persisted(&scenario.state());
}
