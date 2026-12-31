#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

pub(super) const GENERATED_STRINGS: &str = r#"["a","b"]"#;

#[derive(Clone, Copy)]
pub(super) enum LoopShape {
    Positional,
    ValueKeyed,
    Module,
}

impl LoopShape {
    pub(super) fn binding(self) -> &'static str {
        match self {
            Self::Positional | Self::ValueKeyed => "rs",
            Self::Module => "r.rs",
        }
    }

    pub(super) fn child(self, index: usize) -> String {
        match self {
            Self::Positional | Self::Module => format!("{}[{index}]", self.binding()),
            Self::ValueKeyed => format!("rs.{}", ["a", "b"][index]),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    Move,
    Import,
}

impl Operation {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Import => "import",
        }
    }

    pub(super) fn applied_line(self, target: &str) -> String {
        match self {
            Self::Move => {
                format!("-> Moving mock.test.resource.old -> mock.test.resource.{target}")
            }
            Self::Import => format!("✓ Imported mock.test.resource.{target}"),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ApplyMode {
    Live,
    SavedPlan,
}

pub(super) struct Scenario {
    _temp: TempDir,
    pub(super) project: PathBuf,
    pub(super) mock_state: PathBuf,
    pub(super) operation_log: PathBuf,
}

impl Scenario {
    pub(super) fn new() -> Self {
        let temp = tempfile::tempdir().expect("create deferred-child state-op fixture");
        let project = temp.path().to_path_buf();
        let scenario = Self {
            mock_state: project.join("mock-provider-state.json"),
            operation_log: project.join("mock-provider-operations.log"),
            project,
            _temp: temp,
        };
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write("main.crn", "");
        assert_success("carina init", &scenario.carina(&["init", "."]));
        scenario
    }

    pub(super) fn write(&self, relative: &str, source: &str) {
        let path = self.project.join(relative);
        fs::create_dir_all(path.parent().expect("fixture file parent"))
            .expect("create fixture directory");
        fs::write(path, source).expect("write fixture configuration");
    }

    pub(super) fn carina(&self, args: &[&str]) -> Output {
        self.carina_with_strings(args, GENERATED_STRINGS)
    }

    pub(super) fn carina_with_strings(&self, args: &[&str], strings: &str) -> Output {
        self.command(args)
            .env("CARINA_MOCK_GENERATED_STRINGS", strings)
            .output()
            .expect("run carina")
    }

    pub(super) fn carina_with_modes(&self, args: &[&str], create: &str, resume: &str) -> Output {
        self.carina_with_modes_and_env(args, create, resume, &[])
    }

    pub(super) fn carina_with_modes_and_env(
        &self,
        args: &[&str],
        create: &str,
        resume: &str,
        env: &[(&str, &str)],
    ) -> Output {
        self.command(args)
            .env("CARINA_MOCK_CREATE_MODE", create)
            .env("CARINA_MOCK_RESUME_MODE", resume)
            .envs(env.iter().copied())
            .output()
            .expect("run carina with create/resume modes")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env("CARINA_MOCK_GENERATED_STRINGS", GENERATED_STRINGS)
            .args(args);
        command
    }

    pub(super) fn deferred_loop(&self, shape: LoopShape) {
        self.producer("producer");
        let main = match shape {
            LoopShape::Positional => {
                "let rs = for (_, x) in producer.generated_strings { mock.test.resource { name = x } }\n"
            }
            LoopShape::ValueKeyed => {
                "let rs = for x in producer.generated_strings { mock.test.resource { name = x } }\n"
            }
            LoopShape::Module => {
                self.write("mod/arguments.crn", "arguments { items: list(String) }\n");
                self.write(
                    "mod/main.crn",
                    "let rs = for (_, x) in items { mock.test.resource { name = x } }\n",
                );
                "let m = use { source = './mod' }\nlet r = m { items = producer.generated_strings }\n"
            }
        };
        self.write("main.crn", main);
    }

    pub(super) fn producer(&self, name: &str) {
        self.write(
            "producer.crn",
            &format!("let producer = mock.test.deferred_source {{ name = '{name}' }}\n"),
        );
    }

    pub(super) fn prepare_object(&self, operation: Operation) -> String {
        match operation {
            Operation::Move => {
                self.write("main.crn", "let old = mock.test.resource { name = 'a' }\n");
                assert_success(
                    "create moved-from object",
                    &self.carina(&["apply", ".", "--auto-approve"]),
                );
                identifier(row(&self.state(), "old")).to_owned()
            }
            Operation::Import => self.prepare_external_object("a"),
        }
    }

    pub(super) fn prepare_external_object(&self, name: &str) -> String {
        // Create a real external object with the same mock store, then
        // discard its managing state without deleting the object.
        let mut seed = Self::new();
        seed.mock_state = self.mock_state.clone();
        seed.write(
            "main.crn",
            &format!("let external = mock.test.resource {{ name = '{name}' }}\n"),
        );
        assert_success(
            "create external object to import",
            &seed.carina_with_modes(&["apply", ".", "--auto-approve"], "success", "unchanged"),
        );
        let identifier = identifier(row(&seed.state(), "external")).to_owned();
        fs::remove_file(seed.project.join("carina.state.json"))
            .expect("discard external object's managing state");
        identifier
    }

    pub(super) fn state_op(&self, operation: Operation, target: &str, identifier: &str) {
        match operation {
            Operation::Move => self.write(
                "moved.crn",
                &format!(
                    "moved {{ from = mock.test.resource 'old' to = mock.test.resource '{target}' }}\n"
                ),
            ),
            Operation::Import => self.write(
                "import.crn",
                &format!(
                    "import {{ to = mock.test.resource '{target}' id = '{identifier}' }}\n"
                ),
            ),
        }
    }

    pub(super) fn plan(&self, mode: ApplyMode, strings: &str) -> Output {
        let args: &[&str] = match mode {
            ApplyMode::Live => &["plan", "."],
            ApplyMode::SavedPlan => &["plan", ".", "--out", "p.json"],
        };
        self.carina_with_strings(args, strings)
    }

    pub(super) fn apply(&self, mode: ApplyMode, strings: &str) -> Output {
        let path = match mode {
            ApplyMode::Live => ".",
            ApplyMode::SavedPlan => "p.json",
        };
        self.carina_with_strings(&["apply", path, "--auto-approve"], strings)
    }

    pub(super) fn state(&self) -> Value {
        read_json(&self.project.join("carina.state.json"))
    }

    pub(super) fn objects(&self) -> serde_json::Map<String, Value> {
        read_json(&self.mock_state)["states"]
            .as_object()
            .expect("mock provider states object")
            .clone()
    }

    pub(super) fn clear_operations(&self) {
        fs::write(&self.operation_log, "").expect("clear mock operation log");
    }

    pub(super) fn operations(&self) -> Vec<String> {
        fs::read_to_string(&self.operation_log)
            .expect("read mock operation log")
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

pub(super) fn read_json(path: &Path) -> Value {
    serde_json::from_slice(
        &fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
    )
    .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

pub(super) fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

pub(super) fn assert_success(label: &str, output: &Output) -> String {
    let text = output_text(output);
    assert!(output.status.success(), "{label} failed:\n{text}");
    text
}

pub(super) fn rows(state: &Value) -> &[Value] {
    state["resources"].as_array().expect("state resources")
}

pub(super) fn find_row<'a>(state: &'a Value, address: &str) -> Option<&'a Value> {
    rows(state).iter().find(|row| row["identity"] == address)
}

pub(super) fn row<'a>(state: &'a Value, address: &str) -> &'a Value {
    find_row(state, address).unwrap_or_else(|| panic!("missing state row {address}: {state:#}"))
}

pub(super) fn identifier(row: &Value) -> &str {
    row["current"]["identifier"]
        .as_str()
        .expect("state row provider identifier")
}

pub(super) fn assert_line_ends_with(text: &str, expected: &str) {
    assert!(
        text.lines().any(|line| line.trim_end().ends_with(expected)),
        "missing line ending in {expected:?}:\n{text}",
    );
}
