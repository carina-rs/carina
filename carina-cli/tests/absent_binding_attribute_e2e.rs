//! Process-level regressions for definitively absent local attributes (carina#4601).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let temp = TempDir::new().expect("tempdir");
        let project = temp.path().to_path_buf();
        fs::write(
            project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("backend fixture");
        fs::write(project.join("providers.crn"), "provider mock { }\n").expect("provider fixture");
        Self {
            _temp: temp,
            project,
        }
    }

    fn write_source(&self, comment: bool) {
        let comment = if comment { "comment = \"plain0\"" } else { "" };
        fs::write(
            self.project.join("main.crn"),
            format!("let src = mock.test.resource {{ name = \"src\" {comment} }}\n"),
        )
        .expect("source fixture");
    }

    fn write_reference(&self, fallback: bool) {
        let reference = if fallback {
            "src.comment ?? \"fallback\""
        } else {
            "src.comment"
        };
        fs::write(
            self.project.join("main.crn"),
            format!(
                "let src = mock.test.resource {{ name = \"src\" }}\n\
                 mock.test.resource {{ name = \"dst\" comment = {reference} }}\n"
            ),
        )
        .expect("reference fixture");
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-state.json"),
            )
            .env_remove("CLICOLOR_FORCE")
            .args(args)
            .output()
            .expect("carina command")
    }

    fn init(&self) {
        assert_success("init", &self.run(&["init", "."]));
    }

    fn apply(&self) -> Output {
        self.run(&["apply", ".", "--auto-approve"])
    }

    fn apply_source(&self, comment: bool) {
        self.write_source(comment);
        self.init();
        assert_success("initial apply", &self.apply());
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.project.join("carina.state.json")).expect("persisted state"),
        )
        .expect("state JSON")
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed:\n{}",
        output_text(output),
    );
}

fn assert_absent_attribute_error(output: &Output, removed: bool) {
    assert_absent_attribute_reference_error(output, removed, "src.comment");
    let text = output_text(output);
    assert!(!text.contains("wait"), "misleading wait hint:\n{text}");
}

fn assert_absent_attribute_reference_error(output: &Output, removed: bool, reference: &str) {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    for expected in [
        "dst",
        "comment",
        reference,
        "Set `comment` on `src`",
        "remove the reference",
    ] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    let reason = if removed {
        "removed by this plan"
    } else {
        "provider did not return it"
    };
    assert!(text.contains(reason), "missing {reason:?}:\n{text}");
    let diagnostic = text
        .lines()
        .find(|line| line.contains("refers to an attribute"))
        .expect("missing-attribute diagnostic");
    assert!(
        !diagnostic.contains("wait"),
        "misleading wait hint:\n{text}"
    );
    assert!(!text.contains("plain0"), "source value leaked:\n{text}");
}

#[test]
fn absent_binding_removed_attribute_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(true);
    scenario.write_reference(false);

    assert_success("validate", &scenario.run(&["validate", "."]));
    assert_absent_attribute_error(&scenario.run(&["plan", "."]), true);
    assert_absent_attribute_error(&scenario.apply(), true);
}

#[test]
fn absent_binding_removed_attribute_json_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(true);
    scenario.write_reference(false);

    assert_absent_attribute_error(&scenario.run(&["plan", ".", "--json"]), true);
}

#[test]
fn absent_binding_removed_attribute_saved_plan_fails() {
    let scenario = Scenario::new();
    scenario.apply_source(true);
    scenario.write_reference(false);

    assert_absent_attribute_error(
        &scenario.run(&["plan", ".", "--out", "saved-plan.json"]),
        true,
    );
    assert!(!scenario.project.join("saved-plan.json").exists());
}

#[test]
fn absent_binding_new_source_plans_then_apply_reports_missing_attribute() {
    let scenario = Scenario::new();
    scenario.write_reference(false);
    scenario.init();

    assert_success("validate", &scenario.run(&["validate", "."]));
    for args in [
        vec!["plan", "."],
        vec!["plan", ".", "--json"],
        vec!["plan", ".", "--out", "saved-plan.json"],
    ] {
        assert_success("new source plan", &scenario.run(&args));
    }
    assert_absent_attribute_error(&scenario.apply(), false);
    assert_eq!(scenario.state()["resources"].as_array().unwrap().len(), 1);
}

#[test]
fn absent_binding_applied_source_without_attribute_plan_fails() {
    let scenario = Scenario::new();
    scenario.write_reference(false);
    scenario.init();
    let apply = scenario.apply();
    assert_eq!(apply.status.code(), Some(1), "{}", output_text(&apply));
    assert_eq!(scenario.state()["resources"].as_array().unwrap().len(), 1);

    assert_success("validate after apply", &scenario.run(&["validate", "."]));
    for args in [
        vec!["plan", "."],
        vec!["plan", ".", "--json"],
        vec!["plan", ".", "--out", "saved-plan.json"],
    ] {
        assert_absent_attribute_error(&scenario.run(&args), false);
    }
}

fn assert_fallback(comment: bool) {
    let scenario = Scenario::new();
    scenario.apply_source(comment);
    scenario.write_reference(true);

    let plan = scenario.run(&["plan", "."]);
    assert_success("coalesce plan", &plan);
    assert!(output_text(&plan).contains("fallback"));
    assert_success("coalesce apply", &scenario.apply());
    let state = scenario.state();
    let destination = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|resource| resource["current"]["attributes"]["name"] == "dst")
        .expect("destination state");
    assert_eq!(destination["current"]["attributes"]["comment"], "fallback");
}

#[test]
fn absent_binding_removed_attribute_coalesce_uses_fallback() {
    assert_fallback(true);
}

#[test]
fn absent_binding_applied_source_coalesce_uses_fallback() {
    assert_fallback(false);
}

#[test]
fn absent_binding_does_not_block_destroy_or_state_refresh() {
    for comment in [true, false] {
        let scenario = Scenario::new();
        scenario.apply_source(comment);
        scenario.write_reference(false);

        assert_success("state refresh", &scenario.run(&["state", "refresh", "."]));
        assert_success(
            "destroy",
            &scenario.run(&["destroy", ".", "--auto-approve"]),
        );
        assert!(scenario.state()["resources"].as_array().unwrap().is_empty());
    }
}

#[test]
fn absent_binding_wait_alias_preserves_managed_source() {
    for initial_comment in [Some(true), Some(false), None] {
        let scenario = Scenario::new();
        if let Some(comment) = initial_comment {
            scenario.apply_source(comment);
        }
        fs::write(
            scenario.project.join("main.crn"),
            "let src = mock.test.resource { name = \"src\" }\n\
             let ready = wait src { until = src.name == \"src\" }\n\
             mock.test.resource { name = \"dst\" comment = ready.comment }\n",
        )
        .unwrap();
        if initial_comment.is_none() {
            scenario.init();
            assert_success("new source with wait plan", &scenario.run(&["plan", "."]));
        } else {
            assert_absent_attribute_reference_error(
                &scenario.run(&["plan", "."]),
                initial_comment == Some(true),
                "ready.comment",
            );
        }
        assert_absent_attribute_reference_error(
            &scenario.apply(),
            initial_comment == Some(true),
            "ready.comment",
        );
    }
}

#[test]
fn absent_binding_data_source_missing_output_stays_deferred() {
    for deferred_read in [false, true] {
        let scenario = Scenario::new();
        let input = if deferred_read {
            "producer.identifier"
        } else {
            "\"none\""
        };
        fs::write(
            scenario.project.join("main.crn"),
            format!(
                "let producer = mock.test.resource {{ name = \"producer\" }}\n\
                 let src = read mock.test.PlanOutputs {{ name_regex = {input} }}\n\
                 mock.test.resource {{ name = \"dst\" comment = src.public_result }}\n"
            ),
        )
        .unwrap();
        scenario.init();
        assert_success("data-source plan", &scenario.run(&["plan", "."]));
        let apply = scenario.apply();
        let text = output_text(&apply);
        assert_eq!(apply.status.code(), Some(1), "{text}");
        assert!(text.contains("src.public_result"), "{text}");
        assert!(text.contains("has not been published yet"), "{text}");
        assert!(!text.contains("refers to an attribute"), "{text}");
    }
}
