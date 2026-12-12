//! Prefix canonicalization survives cascaded consumer changes (carina#4725).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const CERT: &str = r#"let cert = mock.test.resource {
  name_prefix = "certa-"
  replacement_key = "k1"
}
"#;

const DIST: &str = r#"let dist = mock.test.resource {
  name_prefix = "dist-"
  replacement_key = cert.identifier
}
"#;

#[derive(Clone, Copy)]
enum Shape {
    Replacement,
    Update,
    DirectPrefixChange,
    Module,
}

enum Route {
    TextPlan,
    JsonPlan,
    SavedApply,
    LiveApply,
}

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn applied(shape: Shape) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
        };
        fs::write(scenario.project.join("providers.crn"), "provider mock {}\n")
            .expect("write providers.crn");
        fs::write(
            scenario.project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("write backend.crn");
        let consumer = match shape {
            Shape::Replacement | Shape::DirectPrefixChange => DIST,
            Shape::Update => {
                r#"let b = mock.test.resource {
  name_prefix = "b-"
  comment = cert.identifier
}
"#
            }
            Shape::Module => {
                fs::create_dir(scenario.project.join("m")).expect("create module directory");
                fs::write(
                    scenario.project.join("m/main.crn"),
                    r#"arguments { key: String }

let dist = mock.test.resource {
  name_prefix = "dist-"
  replacement_key = key
}
"#,
                )
                .expect("write module main.crn");
                r#"let d = use { source = "./m" }
d { key = cert.identifier }
"#
            }
        };
        scenario.write_main(&format!("{CERT}\n{consumer}"));
        assert_success("carina init", &scenario.carina(&["init", "."]));
        assert_success(
            "initial carina apply",
            &scenario.carina(&["apply", "--auto-approve", "."]),
        );
        scenario.assert_no_changes();
        scenario
    }

    fn write_main(&self, main: &str) {
        fs::write(self.project.join("main.crn"), main).expect("write main.crn");
    }

    fn carina(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-state.json"),
            )
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .args(args)
            .output()
            .expect("run carina")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.project.join("carina.state.json")).expect("read state"),
        )
        .expect("parse state")
    }

    fn assert_no_changes(&self) {
        let plan = self.carina(&["plan", "."]);
        assert_success("carina plan after apply", &plan);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        assert!(
            stdout.contains("No changes. Infrastructure is up-to-date."),
            "apply must converge; stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&plan.stderr),
        );
    }
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn check(shape: Shape, route: Route) {
    let scenario = Scenario::applied(shape);
    let before = scenario.state();
    let consumer = before["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] != "cert")
        .expect("consumer state");
    let identity = consumer["identity"].as_str().unwrap();
    let old_name = consumer["current"]["attributes"]["name"].as_str().unwrap();

    let mut main = fs::read_to_string(scenario.project.join("main.crn"))
        .unwrap()
        .replace("certa-", "certb-")
        .replace("\"k1\"", "\"k2\"");
    if matches!(shape, Shape::DirectPrefixChange) {
        main = main.replace("dist-", "dist2-");
    }
    scenario.write_main(&main);

    match route {
        Route::TextPlan => {
            let plan = scenario.carina(&["plan", "."]);
            assert_success("carina plan", &plan);
            let stdout = String::from_utf8_lossy(&plan.stdout);
            let symbol = if matches!(shape, Shape::Update) {
                "~"
            } else {
                "-/+"
            };
            let header = format!("{symbol} mock.test.resource {identity}");
            let mut lines = stdout.lines().skip_while(|line| !line.contains(&header));
            lines
                .next()
                .unwrap_or_else(|| panic!("missing consumer block {header}:\n{stdout}"));
            let block = lines
                .take_while(|line| !line.trim().is_empty() && !line.contains("mock.test.resource "))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                !block.contains("name_prefix:") && !block.contains("→ (removed)"),
                "consumer must keep its canonical name:\n{block}",
            );
        }
        Route::JsonPlan => {
            let output = scenario.carina(&["plan", "--json", "."]);
            assert_success("carina plan --json", &output);
            let plan: Value = serde_json::from_slice(&output.stdout).expect("parse JSON plan");
            let effects = plan["plan"]["effects"].as_array().unwrap();
            let consumer = effects
                .iter()
                .filter_map(|effect| {
                    if matches!(shape, Shape::Update) {
                        effect.get("Update").map(|update| &update["to"])
                    } else {
                        effect.get("Create")
                    }
                })
                .find(|resource| resource["id"]["identity"] == identity)
                .unwrap_or_else(|| panic!("missing consumer effect {identity}: {plan:#}"));
            let attrs = consumer["attributes"].as_object().unwrap();
            assert!(
                !attrs.contains_key("name_prefix") && attrs.contains_key("name"),
                "consumer effect must contain a canonical name: {consumer:#}",
            );
        }
        Route::SavedApply | Route::LiveApply => {
            let apply = if matches!(route, Route::SavedApply) {
                assert_success(
                    "carina plan --out",
                    &scenario.carina(&["plan", "--out", "change.plan", "."]),
                );
                scenario.carina(&["apply", "change.plan", "--auto-approve"])
            } else {
                scenario.carina(&["apply", "--auto-approve", "."])
            };
            assert_success("carina apply with cascaded consumer", &apply);
            scenario.assert_no_changes();

            let after = scenario.state();
            let consumer = after["resources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["identity"] == identity)
                .expect("consumer state after apply");
            let name = consumer["current"]["attributes"]["name"].as_str().unwrap();
            if matches!(shape, Shape::DirectPrefixChange) {
                assert!(
                    name.starts_with("dist2-"),
                    "changed consumer prefix: {name}"
                );
            } else {
                assert_eq!(
                    name, old_name,
                    "unchanged prefix must keep the generated name"
                );
            }
        }
    }
}

#[test]
fn cascaded_replacement_text_plan() {
    check(Shape::Replacement, Route::TextPlan);
}

#[test]
fn cascaded_replacement_json_plan() {
    check(Shape::Replacement, Route::JsonPlan);
}

#[test]
fn cascaded_replacement_saved_apply() {
    check(Shape::Replacement, Route::SavedApply);
}

#[test]
fn cascaded_replacement_live_apply() {
    check(Shape::Replacement, Route::LiveApply);
}

#[test]
fn cascaded_update_text_plan() {
    check(Shape::Update, Route::TextPlan);
}

#[test]
fn cascaded_update_json_plan() {
    check(Shape::Update, Route::JsonPlan);
}

#[test]
fn cascaded_update_saved_apply() {
    check(Shape::Update, Route::SavedApply);
}

#[test]
fn cascaded_update_live_apply() {
    check(Shape::Update, Route::LiveApply);
}

#[test]
fn directly_changed_consumer_text_plan() {
    check(Shape::DirectPrefixChange, Route::TextPlan);
}

#[test]
fn directly_changed_consumer_json_plan() {
    check(Shape::DirectPrefixChange, Route::JsonPlan);
}

#[test]
fn directly_changed_consumer_saved_apply() {
    check(Shape::DirectPrefixChange, Route::SavedApply);
}

#[test]
fn directly_changed_consumer_live_apply() {
    check(Shape::DirectPrefixChange, Route::LiveApply);
}

#[test]
fn module_consumer_text_plan() {
    check(Shape::Module, Route::TextPlan);
}

#[test]
fn module_consumer_json_plan() {
    check(Shape::Module, Route::JsonPlan);
}

#[test]
fn module_consumer_saved_apply() {
    check(Shape::Module, Route::SavedApply);
}

#[test]
fn module_consumer_live_apply() {
    check(Shape::Module, Route::LiveApply);
}
