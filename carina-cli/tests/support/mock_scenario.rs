#![allow(dead_code)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

pub(crate) struct Scenario {
    _temp: TempDir,
    pub(crate) project: PathBuf,
}

impl Scenario {
    pub(crate) fn new(readers: &str) -> Self {
        let scenario = Self::project();
        scenario.producer("alpha");
        scenario.write("readers.crn", readers);
        success("init", &scenario.carina(&["init", "."]));
        scenario
    }

    pub(crate) fn with_main(main: &str) -> Self {
        let scenario = Self::project();
        scenario.write("main.crn", main);
        success("init", &scenario.carina(&["init", "."]));
        scenario
    }

    fn project() -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
        };
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario
    }

    pub(crate) fn write(&self, file: &str, text: &str) {
        fs::write(self.project.join(file), text).expect("write configuration");
    }

    pub(crate) fn producer(&self, name: &str) {
        self.write(
            "producer.crn",
            &format!("let r = mock.test.resource {{ name = '{name}' }}\n"),
        );
    }

    pub(crate) fn carina(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .env(
                "CARINA_MOCK_UPDATE_REQUEST_LOG",
                self.project.join("requests.jsonl"),
            )
            .args(args)
            .output()
            .expect("run carina")
    }

    pub(crate) fn apply(&self) {
        self.apply_output();
    }

    pub(crate) fn apply_output(&self) -> String {
        self.clear_logs();
        let output = self.carina(&["apply", "--auto-approve", "--lock=false", "."]);
        success("apply", &output);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub(crate) fn clear_logs(&self) {
        self.write("operations.log", "");
        self.write("requests.jsonl", "");
    }

    pub(crate) fn plan(&self, extra_args: &[&str]) -> String {
        let mut args = vec!["plan", "."];
        args.extend_from_slice(extra_args);
        let output = self.carina(&args);
        success("plan", &output);
        assert!(self.mutations().is_empty(), "plan must only read");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    pub(crate) fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.project.join(file)).expect("read JSON"))
            .expect("parse JSON")
    }

    pub(crate) fn current(&self, binding: &str) -> Value {
        self.json("carina.state.json")["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["binding"] == binding)
            .unwrap_or_else(|| panic!("missing state for {binding}"))["current"]
            .clone()
    }

    pub(crate) fn provider_attributes(&self, binding: &str) -> Value {
        let current = self.current(binding);
        let identifier = current["identifier"].as_str().unwrap();
        self.json("mock-state.json")["states"][identifier].clone()
    }

    pub(crate) fn add_outside_tag(&self) {
        self.edit_provider_attributes("e", |attributes| {
            attributes["tags"]
                .as_object_mut()
                .expect("reader's real tags")
                .insert("outside".into(), Value::String("1".into()));
        });
    }

    pub(crate) fn edit_provider_attributes(&self, binding: &str, edit: impl FnOnce(&mut Value)) {
        let current = self.current(binding);
        let identifier = current["identifier"].as_str().unwrap();
        let mut provider = self.json("mock-state.json");
        edit(&mut provider["states"][identifier]);
        fs::write(
            self.project.join("mock-state.json"),
            serde_json::to_vec_pretty(&provider).unwrap(),
        )
        .expect("edit real object");
        self.clear_logs();
    }

    pub(crate) fn update_ops(&self, binding: &str) -> Vec<Value> {
        self.update_ops_for("test.resource", binding)
    }

    pub(crate) fn update_ops_for(&self, resource_type: &str, binding: &str) -> Vec<Value> {
        let log =
            fs::read_to_string(self.project.join("operations.log")).expect("read operation log");
        let updates = log
            .lines()
            .filter(|line| line.starts_with("update "))
            .collect::<Vec<_>>();
        let requests = fs::read_to_string(self.project.join("requests.jsonl"))
            .expect("read update request log")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("parse update request"))
            .collect::<Vec<_>>();
        assert_eq!(updates.len(), requests.len(), "each update must be logged");
        let expected = format!("update {resource_type}.{binding}");
        // These dependent updates run in order; requests contain no resource ID.
        updates
            .into_iter()
            .zip(requests)
            .filter(|(operation, _)| *operation == expected.as_str())
            .flat_map(|(_, request)| request["ops"].as_array().expect("patch ops").clone())
            .collect()
    }

    pub(crate) fn mutations(&self) -> Vec<String> {
        let mut operations = fs::read_to_string(self.project.join("operations.log"))
            .expect("read operation log")
            .lines()
            .filter(|line| {
                line.starts_with("create ")
                    || line.starts_with("update ")
                    || line.starts_with("delete ")
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();
        operations.sort();
        operations
    }
}

pub(crate) fn success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
