//! User-facing apply-time loop failures must preserve apply outcomes and recovery.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Clone, Copy)]
enum Location {
    Root,
    Module,
}

impl Location {
    fn producer(self) -> &'static str {
        match self {
            Self::Root => "producer",
            Self::Module => "r.producer",
        }
    }

    fn binding(self) -> &'static str {
        match self {
            Self::Root => "rs",
            Self::Module => "r.rs",
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::Root => "main.crn:1",
            Self::Module => "mod/main.crn:5",
        }
    }
}

#[derive(Clone, Copy)]
enum ApplyMode {
    Live,
    Saved,
}

#[derive(Clone, Copy)]
enum Failure {
    Unknown,
    Absent,
}

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
    location: Location,
}

impl Scenario {
    fn new(location: Location) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let project = temp.path().to_path_buf();
        let scenario = Self {
            mock_state: project.join("mock-state.json"),
            project,
            _temp: temp,
            location,
        };
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario.write("providers.crn", "provider mock {}\n");
        let loop_source = "let rs = for (_, x) in producer.generated_strings {\n  mock.test.resource { name = x }\n}\n";
        match location {
            Location::Root => {
                scenario.write(
                    "producer.crn",
                    "let producer = mock.test.deferred_source { name = 'producer' }\n",
                );
                scenario.write("main.crn", loop_source);
            }
            Location::Module => {
                fs::create_dir(scenario.project.join("mod")).expect("create module directory");
                scenario.write(
                    "mod/main.crn",
                    &format!(
                        "arguments {{ pname: String }}\nlet producer = mock.test.deferred_source {{\n  name = pname\n}}\n{loop_source}"
                    ),
                );
                scenario.write(
                    "main.crn",
                    "let m = use { source = './mod' }\nlet r = m { pname = 'producer' }\n",
                );
            }
        }
        assert_success("init", &scenario.carina(&["init", "."], &[]));
        scenario
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.project.join(file), text).expect("write fixture");
    }

    fn carina(&self, args: &[&str], controls: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("CARINA_MOCK_GENERATED_STRINGS")
            .env_remove("CARINA_MOCK_PARTIAL_CREATE_FOR")
            .env_remove("CARINA_MOCK_PARTIAL_CREATE_MISSING")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .envs(controls.iter().copied())
            .args(args)
            .output()
            .expect("run carina")
    }

    fn apply(&self, mode: ApplyMode, controls: &[(&str, &str)]) -> Output {
        let path = match mode {
            ApplyMode::Live => ".",
            ApplyMode::Saved => {
                assert_success(
                    "plan --out",
                    &self.carina(&["plan", "--out", "p.json", "."], &[]),
                );
                "p.json"
            }
        };
        self.carina(&["apply", "--auto-approve", "--lock=false", path], controls)
    }

    fn state(&self) -> Value {
        self.read_json("carina.state.json")
    }

    fn read_json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.project.join(file)).expect("read JSON"))
            .expect("parse JSON")
    }

    fn assert_failure(&self, mode: ApplyMode, failure: Failure) {
        let producer_id = format!("mock.test.deferred_source.{}", self.location.producer());
        let controls = match failure {
            Failure::Unknown => vec![
                ("CARINA_MOCK_GENERATED_STRINGS", r#"["a"]"#),
                ("CARINA_MOCK_PARTIAL_CREATE_FOR", producer_id.as_str()),
                ("CARINA_MOCK_PARTIAL_CREATE_MISSING", "generated_strings"),
            ],
            Failure::Absent => vec![],
        };
        let output = self.apply(mode, &controls);
        assert_eq!(output.status.code(), Some(1), "{}", output_text(&output));

        let state = self.state();
        let rows = state["resources"].as_array().expect("state resource rows");
        assert_eq!(rows.len(), 1, "only the producer must be saved: {state:#}");
        assert_eq!(rows[0]["binding"], self.location.producer());
        assert_eq!(rows[0]["current"]["attributes"]["name"], "producer");
        assert!(rows[0]["current"]["identifier"].is_string(), "{state:#}");
        assert!(
            rows[0]["current"]["attributes"]
                .get("generated_strings")
                .is_none(),
            "{state:#}",
        );
        let provider = self.read_json("mock-state.json");
        assert_eq!(provider["states"].as_object().unwrap().len(), 1);

        let producer = self.location.producer();
        let reason = match failure {
            Failure::Unknown => format!(
                "`producer.generated_strings` is not known yet because `{producer}` was only partly read. Run apply again to finish reading `{producer}` and create them."
            ),
            Failure::Absent => format!(
                "`{producer}` has no value for `generated_strings`. If it can be missing, write `(producer.generated_strings ?? [])` to create no resources in that case."
            ),
        };
        let diagnostic = format!(
            "      → {}: cannot create the resources of `{}`: {reason}",
            self.location.source(),
            self.location.binding(),
        );
        assert_line(&output, &diagnostic);
        assert_line(
            &output,
            &format!(
                "Error:   deferred create mock.test.resource.{}[?]: loop expansion failed",
                self.location.binding(),
            ),
        );
        assert_line(
            &output,
            match failure {
                Failure::Unknown => "Error: Apply failed. 0 succeeded, 1 partial, 1 failed.",
                Failure::Absent => "Error: Apply failed. 1 succeeded, 1 failed.",
            },
        );
        let text = output_text(&output);
        for internal in [
            "candidates",
            "at dispatch",
            "deferred materialization failure",
        ] {
            assert!(!text.contains(internal), "{text}");
        }
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(label: &str, output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{label}: {}",
        output_text(output),
    );
}

fn assert_line(output: &Output, expected: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.lines().any(|line| line == expected),
        "missing exact line:\n{expected}\n{}",
        output_text(output),
    );
}

#[test]
fn root_unknown_live_apply() {
    Scenario::new(Location::Root).assert_failure(ApplyMode::Live, Failure::Unknown);
}

#[test]
fn root_unknown_saved_plan_apply() {
    Scenario::new(Location::Root).assert_failure(ApplyMode::Saved, Failure::Unknown);
}

#[test]
fn root_absent_live_apply() {
    Scenario::new(Location::Root).assert_failure(ApplyMode::Live, Failure::Absent);
}

#[test]
fn root_absent_saved_plan_apply() {
    Scenario::new(Location::Root).assert_failure(ApplyMode::Saved, Failure::Absent);
}

#[test]
fn module_unknown_live_apply() {
    Scenario::new(Location::Module).assert_failure(ApplyMode::Live, Failure::Unknown);
}

#[test]
fn module_unknown_saved_plan_apply() {
    Scenario::new(Location::Module).assert_failure(ApplyMode::Saved, Failure::Unknown);
}

#[test]
fn module_absent_live_apply() {
    Scenario::new(Location::Module).assert_failure(ApplyMode::Live, Failure::Absent);
}

#[test]
fn module_absent_saved_plan_apply() {
    Scenario::new(Location::Module).assert_failure(ApplyMode::Saved, Failure::Absent);
}

#[test]
fn unknown_loop_recovers_after_finishing_producer_read() {
    let scenario = Scenario::new(Location::Root);
    scenario.assert_failure(ApplyMode::Live, Failure::Unknown);

    let before = scenario.state();
    let producer_identifier = before["resources"][0]["current"]["identifier"]
        .as_str()
        .expect("producer identifier");
    let mut provider = scenario.read_json("mock-state.json");
    provider["states"][producer_identifier]["generated_strings"] = json!(["a"]);
    scenario.write(
        "mock-state.json",
        &serde_json::to_string_pretty(&provider).expect("encode mock state"),
    );

    let output = scenario.apply(ApplyMode::Live, &[]);
    assert_success("recovery apply", &output);
    let state = scenario.state();
    let rows = state["resources"].as_array().expect("recovered state rows");
    assert_eq!(rows.len(), 2, "{state:#}");
    let producer = rows
        .iter()
        .find(|row| row["binding"] == "producer")
        .unwrap();
    assert_eq!(producer["current"]["identifier"], producer_identifier);
    assert_eq!(
        producer["current"]["attributes"]["generated_strings"],
        json!(["a"])
    );
    let child = rows.iter().find(|row| row["binding"] == "rs[0]").unwrap();
    assert_eq!(child["current"]["attributes"]["name"], "a");
    let provider = scenario.read_json("mock-state.json");
    assert_eq!(provider["states"].as_object().unwrap().len(), 2);
}
