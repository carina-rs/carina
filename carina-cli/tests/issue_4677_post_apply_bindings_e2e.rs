//! Review round 2: prefix-generated bindings must reflect the applied generation.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

fn copy_fixture(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let destination = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_fixture(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).unwrap();
        }
    }
}

impl Scenario {
    fn new(case: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_owned();
        copy_fixture(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/issue_4677_post_apply_bindings")
                .join(case),
            &project,
        );
        let scenario = Self {
            _temp: temp,
            project,
        };
        success(&scenario.run(&["init", "."]));
        scenario
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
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
            "MEASURE carina {} ({})\n{}",
            args.join(" "),
            output.status,
            render(&output)
        );
        output
    }

    fn read(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.project.join(file)).unwrap()).unwrap()
    }

    fn attrs(&self) -> Value {
        self.read("carina.state.json")["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == "r")
            .unwrap()["current"]["attributes"]
            .clone()
    }

    fn apply(&self) -> Output {
        self.run(&["apply", "--auto-approve", "."])
    }

    fn assert_clean(&self) {
        let output = self.run(&["plan", "."]);
        success(&output);
        assert!(
            render(&output).contains("No changes."),
            "{}",
            render(&output)
        );
        let state = self.read("carina.state.json");
        assert_eq!(state["version"], 21);
        assert!(
            !state.to_string().contains("PendingPrefixName"),
            "{state:#}"
        );
        for row in state["resources"].as_array().unwrap() {
            assert!(row.get("name_overrides").is_none(), "{row:#}");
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

fn assert_generated_name(name: &Value) {
    let name = name.as_str().unwrap();
    let suffix = name.strip_prefix("a-").unwrap();
    assert_eq!(suffix.len(), 8, "{name}");
    assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
}

fn first_create(case: &str, export: &str) {
    let scenario = Scenario::new(case);
    let output = scenario.apply();
    let attributes = scenario.attrs();
    let state = scenario.read("carina.state.json");
    eprintln!(
        "MEASURE applied attributes={attributes}, exports={}",
        state["exports"]
    );
    success(&output);
    assert!(render(&output).contains("Apply complete!"));
    assert_generated_name(&attributes["name"]);
    assert_eq!(state["exports"][export], attributes["name"], "{state:#}");
    if case == "b_rotation" {
        assert_eq!(
            state["exports"]["rid"], attributes["identifier"],
            "{state:#}"
        );
    }
    scenario.assert_clean();
}

#[test]
fn fix2_a_live_first_create_exports_generated_name() {
    first_create("a_export", "rname");
}

#[test]
fn fix2_b_live_first_create_exports_generated_name_and_identifier() {
    first_create("b_rotation", "rname");
}

fn rotation() {
    let scenario = Scenario::new("b_rotation");
    let original = fs::read_to_string(scenario.project.join("main.crn")).unwrap();
    // Seed without exports so HEAD can reach the rotation regression independently
    // of the first-create export failure covered above.
    fs::write(
        scenario.project.join("main.crn"),
        original.split("exports {").next().unwrap(),
    )
    .unwrap();
    success(&scenario.apply());
    fs::write(scenario.project.join("main.crn"), &original).unwrap();
    success(&scenario.apply());
    let mut failures = Vec::new();
    let mut previous_generations = Vec::new();
    for replacement_key in ["k2", "k3"] {
        let before = scenario.attrs();
        for attribute in ["name", "identifier"] {
            previous_generations.push(before[attribute].as_str().unwrap().to_owned());
        }
        fs::write(
            scenario.project.join("main.crn"),
            original.replace("k1", replacement_key),
        )
        .unwrap();
        fs::write(scenario.project.join("operations.log"), "").unwrap();
        let preview = scenario.run(&["plan", "--out", "change.plan.json", "."]);
        success(&preview);
        let text = render(&preview);
        for (export, attribute) in [("rname", "name"), ("rid", "identifier")] {
            let expected = format!(
                "~ {export}: String = '{}' → r.{attribute}",
                before[attribute].as_str().unwrap()
            );
            if !text.lines().any(|line| line.trim() == expected) {
                failures.push(format!("{replacement_key}: missing {expected:?}\n{text}"));
            }
            for line in text
                .lines()
                .filter(|line| line.trim_start().starts_with(&format!("~ {export}:")))
            {
                let rhs = line.split_once(" → ").unwrap().1;
                assert!(
                    previous_generations.iter().all(|old| !rhs.contains(old)),
                    "old generation on right-hand side: {line}"
                );
            }
        }
        let output = scenario.apply();
        success(&output);
        let after = scenario.attrs();
        let state = scenario.read("carina.state.json");
        eprintln!(
            "MEASURE {replacement_key}: old={before}, applied={after}, exports={}",
            state["exports"]
        );
        assert_generated_name(&after["name"]);
        assert_ne!(after["name"], before["name"]);
        assert_ne!(after["identifier"], before["identifier"]);
        for (export, attribute) in [("rname", "name"), ("rid", "identifier")] {
            if state["exports"][export] != after[attribute] {
                failures.push(format!(
                    "{replacement_key}: {export} must equal applied {attribute}: {state:#}"
                ));
            }
        }
        let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
        assert!(
            operations.find("create ").unwrap() < operations.find("delete ").unwrap(),
            "{operations}"
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    scenario.assert_clean();
}

#[test]
fn fix2_b_live_rotation_exports_applied_generation_and_plans_reference_expressions() {
    rotation();
}

#[test]
fn fix2_c_live_module_attribute_exports_generated_name() {
    first_create("c_module", "mname");
}

#[test]
fn issue_4677_secret_unique_name_is_not_compared_known_limitation() {
    let scenario = Scenario::new("b_rotation");
    let source = r#"let r = mock.test.resource {
  name = secret("fixed-4677")
  replacement_key = "k1"
  directives { create_before_destroy = true }
}
"#;
    fs::write(scenario.project.join("main.crn"), source).unwrap();
    success(&scenario.apply());
    let state_before = fs::read(scenario.project.join("carina.state.json")).unwrap();
    fs::write(
        scenario.project.join("main.crn"),
        source.replace("k1", "k2"),
    )
    .unwrap();
    fs::write(scenario.project.join("operations.log"), "").unwrap();

    // E1 currently compares concrete strings only, so an unchanged secret
    // unique name does not reject this create-before-destroy replacement.
    let output = scenario.run(&["plan", "."]);
    success(&output);
    let text = render(&output);
    assert!(text.contains("replacement_key: 'k1' → 'k2'"), "{text}");
    assert!(
        text.contains("mock.test.resource r (must be replaced, create before destroy)"),
        "{text}"
    );
    assert!(
        text.contains("Plan: 0 to add, 0 to change, 1 to replace, 0 to destroy."),
        "{text}"
    );
    assert!(
        !text.contains("cannot be created with the same name"),
        "{text}"
    );
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).unwrap(),
        state_before,
    );
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    assert!(!operations.contains("create "), "{operations}");
    assert!(!operations.contains("delete "), "{operations}");
}
