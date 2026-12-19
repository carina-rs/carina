//! Prefix canonicalization survives cascaded consumer changes (carina#4725).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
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

const REFERENCED_PREFIX: &str = r#"let c = mock.test.resource { name_prefix = src.comment }
let src = mock.test.resource {
  name = "s"
  comment = "p1-"
}
"#;

#[derive(Clone, Copy)]
enum Shape {
    Replacement,
    CreateBeforeDestroy,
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
    fn new() -> Self {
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
        scenario
    }

    fn applied(shape: Shape) -> Self {
        let scenario = Self::new();
        let consumer = match shape {
            Shape::Replacement | Shape::DirectPrefixChange => DIST,
            Shape::CreateBeforeDestroy => {
                r#"let dist = mock.test.resource {
  name_prefix = "dist-"
  replacement_key = cert.identifier
  directives { create_before_destroy = true }
}
"#
            }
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
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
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

fn referenced_prefix_scenario() -> Scenario {
    let scenario = Scenario::new();
    scenario.write_main(REFERENCED_PREFIX);
    assert_success("carina init", &scenario.carina(&["init", "."]));
    scenario
}

fn assert_referenced_prefix_nested(output: &Output, source: &str, consumer: &str) {
    assert_success("referenced prefix carina plan", output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let source_line = stdout
        .lines()
        .position(|line| line.trim_start().starts_with(source))
        .unwrap_or_else(|| panic!("missing source {source}:\n{stdout}"));
    let consumer_line = stdout
        .lines()
        .position(|line| line.trim_start().starts_with(&format!("└─ {consumer}")))
        .unwrap_or_else(|| panic!("consumer {consumer} must nest under {source}:\n{stdout}"));
    assert!(
        source_line < consumer_line,
        "source must precede consumer:\n{stdout}"
    );
}

#[test]
fn referenced_prefix_first_plan_nests_consumer() {
    let scenario = referenced_prefix_scenario();
    assert_referenced_prefix_nested(
        &scenario.carina(&["plan", "."]),
        "+ mock.test.resource src",
        "+ mock.test.resource c",
    );
}

fn check_referenced_prefix_update(saved_plan: bool) {
    let scenario = referenced_prefix_scenario();
    assert_success(
        "initial referenced prefix apply",
        &scenario.carina(&["apply", "--auto-approve", "."]),
    );
    scenario.assert_no_changes();
    scenario.write_main(&REFERENCED_PREFIX.replace("p1-", "p2-"));
    assert_referenced_prefix_nested(
        &scenario.carina(&["plan", "."]),
        "~ mock.test.resource src",
        "-/+ mock.test.resource c",
    );

    let apply = if saved_plan {
        assert_success(
            "referenced prefix plan --out",
            &scenario.carina(&["plan", "--out", "prefix.plan", "."]),
        );
        scenario.carina(&["apply", "prefix.plan", "--auto-approve"])
    } else {
        scenario.carina(&["apply", "--auto-approve", "."])
    };
    assert_success("referenced prefix update apply", &apply);
    let stdout = String::from_utf8_lossy(&apply.stdout);
    let updated = stdout
        .find("✓ Update mock.test.resource src")
        .unwrap_or_else(|| panic!("missing src Update:\n{stdout}"));
    let created = stdout
        .find("✓ Create mock.test.resource c")
        .unwrap_or_else(|| panic!("missing c Create:\n{stdout}"));
    assert!(
        updated < created,
        "src must update before c is created:\n{stdout}"
    );
    scenario.assert_no_changes();

    let state = scenario.state();
    let consumer = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "c")
        .expect("referenced prefix consumer state");
    let attrs = &consumer["current"]["attributes"];
    assert!(
        attrs["name"].as_str().unwrap().starts_with("p2-"),
        "consumer must use the updated prefix: {attrs}"
    );
    assert!(
        attrs.get("name_prefix").is_none(),
        "consumed prefix: {attrs}"
    );

    let destroy = scenario.carina(&["destroy", "--auto-approve", "."]);
    assert_success("referenced prefix destroy", &destroy);
    let stdout = String::from_utf8_lossy(&destroy.stdout);
    let consumer_deleted = stdout
        .find("✓ Delete mock.test.resource c")
        .unwrap_or_else(|| panic!("missing c Delete:\n{stdout}"));
    let source_deleted = stdout
        .find("✓ Delete mock.test.resource src")
        .unwrap_or_else(|| panic!("missing src Delete:\n{stdout}"));
    assert!(
        consumer_deleted < source_deleted,
        "c must be deleted before src:\n{stdout}"
    );
}

#[test]
fn referenced_prefix_update_live_apply_preserves_ordering() {
    check_referenced_prefix_update(false);
}

#[test]
fn referenced_prefix_update_saved_apply_preserves_ordering() {
    check_referenced_prefix_update(true);
}

#[test]
fn prefix_reading_unchanged_value_of_replaced_resource_skips_update_4734() {
    // carina#4734: replacing the source does not change an authored, known prefix.
    let scenario = Scenario::new();
    let main = r#"let cert = mock.test.resource {
  name_prefix = "cert-"
  comment = "pa-"
  replacement_key = "k1"
}

let z = mock.test.resource {
  name_prefix = cert.comment
}
"#;
    scenario.write_main(main);
    assert_success("carina init", &scenario.carina(&["init", "."]));
    assert_success(
        "initial carina apply",
        &scenario.carina(&["apply", "--auto-approve", "."]),
    );
    let before = scenario.state();
    let consumer = before["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "z")
        .expect("z state before replacement");
    let old_name = consumer["current"]["attributes"]["name"]
        .as_str()
        .expect("z generated name before replacement");
    assert!(old_name.starts_with("pa-"), "consumer prefix: {old_name}");

    scenario.write_main(&main.replace("\"k1\"", "\"k2\""));
    let plan = scenario.carina(&["plan", "."]);
    assert_success("carina plan with replaced prefix source", &plan);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    assert!(
        stdout.contains("+/- mock.test.resource cert"),
        "prefix source must be replaced before destruction:\n{stdout}"
    );
    assert!(
        !stdout.contains("~ mock.test.resource z"),
        "unchanged referenced prefix must not plan an Update on z:\n{stdout}"
    );
    assert!(
        !stdout.contains("name_prefix: (none)") && !stdout.contains("→ (removed)"),
        "consumer must keep its canonical name:\n{stdout}"
    );

    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    assert_success("live carina apply with replaced prefix source", &apply);
    let stdout = String::from_utf8_lossy(&apply.stdout);
    assert!(
        !stdout.contains("✓ Update mock.test.resource z"),
        "live apply must preserve z without an Update:\n{stdout}"
    );
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    assert_eq!(
        operations
            .lines()
            .filter(|line| !line.starts_with("read "))
            .collect::<Vec<_>>(),
        ["create test.resource.cert", "delete test.resource.cert"],
        "{operations}",
    );
    let after = scenario.state();
    let consumer = after["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "z")
        .expect("z state after replacement");
    let name = consumer["current"]["attributes"]["name"]
        .as_str()
        .expect("z generated name after replacement");
    assert_eq!(
        name, old_name,
        "unchanged prefix must keep z's generated name"
    );
    scenario.assert_no_changes();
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
            } else if matches!(shape, Shape::CreateBeforeDestroy) {
                assert!(name.starts_with("dist-"), "consumer prefix: {name}");
                assert_ne!(
                    name, old_name,
                    "create-before-destroy must generate a new consumer name"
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
fn cascaded_create_before_destroy_saved_apply() {
    check(Shape::CreateBeforeDestroy, Route::SavedApply);
}

#[test]
fn cascaded_create_before_destroy_live_apply() {
    check(Shape::CreateBeforeDestroy, Route::LiveApply);
}

#[test]
fn saved_plan_legacy_authored_prefix_applies_and_converges() {
    let scenario = Scenario::new();
    scenario.write_main(
        r#"let solo = mock.test.resource {
  name_prefix = "solo-"
}
"#,
    );
    assert_success("carina init", &scenario.carina(&["init", "."]));
    assert_success(
        "carina plan --out",
        &scenario.carina(&["plan", "--out", "create.plan", "."]),
    );
    let path = scenario.project.join("create.plan");
    let mut plan: Value = serde_json::from_slice(&fs::read(&path).expect("read saved plan"))
        .expect("parse saved plan");
    plan["unresolved_resources"][0]["attributes"] = json!({"name_prefix": {"String": "solo-"}});
    plan["unresolved_resources"][0]["prefixes"] = json!({});
    fs::write(&path, serde_json::to_vec_pretty(&plan).unwrap())
        .expect("write legacy authored snapshot");

    assert_success(
        "carina apply with legacy authored prefix",
        &scenario.carina(&["apply", "create.plan", "--auto-approve"]),
    );
    let state = scenario.state();
    let resources = state["resources"].as_array().unwrap();
    assert_eq!(
        resources.len(),
        1,
        "saved plan must create the solo resource"
    );
    let attrs = &resources[0]["current"]["attributes"];
    let name = attrs["name"].as_str().expect("canonical generated name");
    assert!(name.starts_with("solo-"), "canonical prefix: {name}");
    assert!(
        attrs.get("name_prefix").is_none(),
        "consumed companion: {attrs}"
    );
    scenario.assert_no_changes();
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
