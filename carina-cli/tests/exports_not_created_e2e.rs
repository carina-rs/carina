//! Exports must use provider observations after failed writes (carina#4703).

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
        .unwrap();
        fs::write(project.join("providers.crn"), "provider mock {}\n").unwrap();
        let scenario = Self {
            _temp: temp,
            project,
        };
        scenario.write_resources(None);
        assert_success(&scenario.run(&["init", "."]));
        scenario
    }

    fn write_resources(&self, fresh_comment: Option<&str>) {
        let mut source =
            "let existing = mock.test.resource { name = \"existing\" comment = \"kept\" }\n"
                .to_string();
        if let Some(comment) = fresh_comment {
            source.push_str(&format!(
                "let fresh = mock.test.resource {{ name = \"fresh\" comment = \"{comment}\" }}\n"
            ));
        }
        fs::write(self.project.join("main.crn"), source).unwrap();
    }

    fn write_exports(&self) {
        fs::write(
            self.project.join("exports.crn"),
            "exports { x: String = fresh.comment y: String = existing.comment }\n",
        )
        .unwrap();
    }

    fn write_module(&self, comment: &str) {
        let module = self.project.join("mod");
        fs::create_dir_all(&module).unwrap();
        fs::write(
            module.join("main.crn"),
            format!(
                "let fresh = mock.test.resource {{ name = \"fresh\" comment = \"{comment}\" }}\n\
                 attributes {{ out: String = fresh.comment }}\n"
            ),
        )
        .unwrap();
        self.write_resources(None);
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(self.project.join("main.crn"))
            .unwrap()
            .write_all(b"let m = use { source = \"./mod\" }\nlet inst = m {}\n")
            .unwrap();
        fs::write(
            self.project.join("exports.crn"),
            "exports { x: String = inst.out y: String = existing.comment }\n",
        )
        .unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-state.json"),
            )
            .env_remove("CLICOLOR_FORCE")
            .env_remove("CARINA_MOCK_CREATE_FAIL_FOR")
            .env_remove("CARINA_MOCK_UPDATE_FAIL_FOR");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("carina command")
    }

    fn apply(&self) -> Output {
        self.run(&["apply", "--auto-approve", "."])
    }

    fn write_ignored_resource(&self, comment: &str, consumer: &str) {
        fs::write(
            self.project.join("main.crn"),
            format!(
                "let r = mock.test.resource {{\n  name = \"r\"\n  comment = \"{comment}\"\n  directives {{ ignore_changes = [comment] }}\n}}\n{consumer}"
            ),
        )
        .unwrap();
        fs::write(
            self.project.join("exports.crn"),
            "exports { value: String = r.comment }\n",
        )
        .unwrap();
    }

    fn apply_saved(&self) -> Output {
        let plan = self.run(&["plan", "--out", "change.plan.json", "."]);
        assert_success(&plan);
        assert!(
            !output_text(&plan).contains("Exports:"),
            "{}",
            output_text(&plan),
        );
        self.run(&["apply", "--auto-approve", "change.plan.json"])
    }

    fn failed_apply(&self, saved: bool, failure_env: &str) -> Output {
        let target = if saved {
            assert_success(&self.run(&["plan", "--out", "change.plan.json", "."]));
            "change.plan.json"
        } else {
            "."
        };
        self.command()
            .env(failure_env, "test.resource.fresh")
            .args(["apply", "--auto-approve", target])
            .output()
            .expect("apply with provider failure")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.project.join("carina.state.json")).expect("persisted state"),
        )
        .unwrap()
    }

    fn assert_existing_saved(&self, output: &Output) -> Value {
        let text = output_text(output);
        assert!(text.contains("State saved"), "{text}");
        let state = self.state();
        assert!(state["serial"].as_u64().unwrap() > 0, "{state:#}");
        assert_eq!(state["exports"]["y"], "kept", "{state:#}");
        assert_eq!(
            resource(&state, "existing")["current"]["attributes"]["comment"],
            "kept",
            "{state:#}",
        );
        state
    }

    fn assert_unwritten(&self, output: &Output) -> Value {
        let text = output_text(output);
        assert_eq!(output.status.code(), Some(1), "{text}");
        assert!(text.contains("! export x not written"), "{text}");
        assert!(text.contains("1 export not written"), "{text}");
        assert!(!text.contains("Apply complete!"), "{text}");
        let state = self.assert_existing_saved(output);
        assert!(state["exports"].get("x").is_none(), "{state:#}");
        assert!(
            state["resources"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["binding"] != "fresh" || row["current"].is_null()),
            "an uncreated resource must have no current observation: {state:#}",
        );
        state
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "{}", output_text(output));
}

fn resource<'a>(state: &'a Value, binding: &str) -> &'a Value {
    state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["binding"] == binding)
        .expect("persisted resource")
}

#[test]
fn refresh_before_first_apply_leaves_export_unwritten_and_saves_other_exports() {
    let scenario = Scenario::new();
    assert_success(&scenario.apply());
    let before = scenario.state();
    scenario.write_resources(Some("cfg"));
    scenario.write_exports();

    let output = scenario.run(&["state", "refresh", "."]);

    let after = scenario.assert_unwritten(&output);
    assert!(after["serial"].as_u64() > before["serial"].as_u64());
}

#[test]
fn failed_create_leaves_export_unwritten_and_saves_successful_sibling() {
    let scenario = Scenario::new();
    scenario.write_resources(Some("cfg"));
    scenario.write_exports();

    let output = scenario.failed_apply(false, "CARINA_MOCK_CREATE_FAIL_FOR");

    assert!(output_text(&output).contains("1 failed"));
    scenario.assert_unwritten(&output);
}

#[test]
fn exports_only_apply_exports_refreshed_drift_instead_of_saved_attributes() {
    let scenario = Scenario::new();
    fs::write(
        scenario.project.join("main.crn"),
        "let u = mock.test.resource { name = \"u\" comment = \"configured\"\n\
         directives { ignore_changes = [comment] } }\n",
    )
    .unwrap();
    fs::write(
        scenario.project.join("exports.crn"),
        "exports { y: String = u.comment }\n",
    )
    .unwrap();
    assert_success(&scenario.apply());
    let identifier = resource(&scenario.state(), "u")["current"]["identifier"]
        .as_str()
        .unwrap()
        .to_owned();
    let provider_path = scenario.project.join("mock-state.json");
    let mut provider: Value = serde_json::from_slice(&fs::read(&provider_path).unwrap()).unwrap();
    provider["states"][&identifier]["comment"] = Value::String("drift2".into());
    fs::write(
        &provider_path,
        serde_json::to_vec_pretty(&provider).unwrap(),
    )
    .unwrap();
    assert_success(&scenario.run(&["state", "refresh", "."]));
    let saved = scenario.state();
    assert_eq!(saved["exports"]["y"], "drift2", "{saved:#}");
    assert_eq!(
        resource(&saved, "u")["current"]["attributes"]["comment"],
        "drift2"
    );

    provider["states"][&identifier]["comment"] = Value::String("drift3".into());
    fs::write(
        &provider_path,
        serde_json::to_vec_pretty(&provider).unwrap(),
    )
    .unwrap();
    fs::write(
        scenario.project.join("exports.crn"),
        "exports { y: String = u.comment added: String = \"exports-only\" }\n",
    )
    .unwrap();
    let plan = scenario.run(&["plan", "."]);
    assert_success(&plan);
    let text = output_text(&plan);
    assert!(text.contains("~ y: String = 'drift2' → 'drift3'"), "{text}");
    assert!(
        text.contains("0 to add, 0 to change, 0 to destroy"),
        "{text}"
    );

    let output = scenario.apply();
    assert_success(&output);
    let text = output_text(&output);
    assert!(text.contains("Persisting 2 export change(s)"), "{text}");
    let after = scenario.state();
    assert_eq!(after["exports"]["y"], "drift3", "{after:#}\n{text}");
    assert_eq!(after["exports"]["added"], "exports-only", "{after:#}");
    assert_eq!(after["resources"], saved["resources"], "{after:#}");
}

fn failed_replacement_create(create_before_destroy: bool) {
    let scenario = Scenario::new();
    let name = if create_before_destroy {
        "name_prefix = \"r-\""
    } else {
        "name = \"r\""
    };
    let directives = if create_before_destroy {
        "directives { create_before_destroy = true }"
    } else {
        ""
    };
    let source = format!(
        "let r = mock.test.resource {{ {name}\n comment = \"c4\"\n replacement_key = \"k4\"\n {directives} }}\n"
    );
    fs::write(scenario.project.join("main.crn"), &source).unwrap();
    fs::write(
        scenario.project.join("exports.crn"),
        "exports { x: String = r.comment }\n",
    )
    .unwrap();
    assert_success(&scenario.apply());
    let before = scenario.state();
    fs::write(
        scenario.project.join("main.crn"),
        source.replace("c4", "c5").replace("k4", "k5"),
    )
    .unwrap();
    fs::write(
        scenario.project.join("exports.crn"),
        "exports { x: String = r.comment z: String = r.replacement_key }\n",
    )
    .unwrap();

    let output = scenario
        .command()
        .env("CARINA_MOCK_CREATE_FAIL_FOR", "test.resource.r")
        .env(
            "CARINA_MOCK_OP_LOG",
            scenario.project.join("replacement-ops.log"),
        )
        .args(["apply", "--auto-approve", "."])
        .output()
        .unwrap();

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("1 failed"), "{text}");
    assert!(text.contains("State saved"), "{text}");
    let after = scenario.state();
    assert!(after["serial"].as_u64() > before["serial"].as_u64());
    let provider: Value =
        serde_json::from_slice(&fs::read(scenario.project.join("mock-state.json")).unwrap())
            .unwrap();
    let operations = fs::read_to_string(scenario.project.join("replacement-ops.log")).unwrap();
    if create_before_destroy {
        assert!(text.contains("create before destroy"), "{text}");
        assert!(!text.contains("not written"), "{text}");
        let old_current = &resource(&before, "r")["current"];
        let current = &resource(&after, "r")["current"];
        assert_eq!(
            current["identifier"], old_current["identifier"],
            "{after:#}"
        );
        assert_eq!(after["exports"]["x"], "c4", "{after:#}");
        assert_eq!(after["exports"]["z"], "k4", "{after:#}");
        let observed = &provider["states"][current["identifier"].as_str().unwrap()];
        assert_eq!(observed["comment"], "c4", "{provider:#}");
        assert_eq!(observed["replacement_key"], "k4", "{provider:#}");
        assert!(
            !operations.lines().any(|line| line.starts_with("delete ")),
            "{operations}"
        );
    } else {
        assert!(
            after["resources"].as_array().unwrap().is_empty(),
            "{after:#}"
        );
        assert!(
            provider["states"].as_object().unwrap().is_empty(),
            "{provider:#}"
        );
        assert!(
            operations.lines().any(|line| line.starts_with("delete ")),
            "{operations}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for export in ["x", "z"] {
            assert!(
                stdout.contains(&format!("! export {export} not written")),
                "{text}"
            );
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("2 exports not written to state: x, z"),
            "{text}"
        );
        assert_eq!(
            after["exports"]["x"], "c4",
            "unwritten prior exports are preserved: {after:#}"
        );
        assert!(after["exports"].get("z").is_none(), "{after:#}");
    }
}

#[test]
fn deleted_replacement_with_failed_create_leaves_both_exports_unwritten() {
    failed_replacement_create(false);
}

#[test]
fn create_before_destroy_failed_create_exports_surviving_observed_instance() {
    failed_replacement_create(true);
}

// Saved plans do not retain export expressions. These cases pin their existing
// preservation behavior; they do not claim that saved-plan apply resolves exports.
#[test]
fn saved_plan_failed_create_preserves_absent_export_and_existing_exports() {
    let scenario = Scenario::new();
    fs::write(
        scenario.project.join("exports.crn"),
        "exports { y: String = existing.comment }\n",
    )
    .unwrap();
    assert_success(&scenario.apply());
    let before = scenario.state();
    scenario.write_resources(Some("cfg"));
    scenario.write_exports();

    let output = scenario.failed_apply(true, "CARINA_MOCK_CREATE_FAIL_FOR");

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("1 failed"), "{text}");
    let after = scenario.assert_existing_saved(&output);
    assert!(after["exports"].get("x").is_none(), "{after:#}");
    assert_eq!(after["exports"], before["exports"], "{after:#}");
    assert!(after["serial"].as_u64() > before["serial"].as_u64());
}

fn failed_update(saved: bool) {
    let scenario = Scenario::new();
    scenario.write_resources(Some("old"));
    scenario.write_exports();
    assert_success(&scenario.apply());
    let before = scenario.state();
    assert_eq!(before["exports"]["x"], "old");
    scenario.write_resources(Some("new"));

    let output = scenario.failed_apply(saved, "CARINA_MOCK_UPDATE_FAIL_FOR");

    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("1 failed"), "{text}");
    assert!(!text.contains("export x not written"), "{text}");
    let after = scenario.assert_existing_saved(&output);
    assert!(after["serial"].as_u64() > before["serial"].as_u64());
    let current = &resource(&after, "fresh")["current"];
    let provider: Value =
        serde_json::from_slice(&fs::read(scenario.project.join("mock-state.json")).unwrap())
            .unwrap();
    let read_back = &provider["states"][current["identifier"].as_str().unwrap()]["comment"];
    assert_eq!(read_back, "old", "{provider:#}");
    assert_eq!(current["attributes"]["comment"], *read_back, "{after:#}");
    assert_eq!(after["exports"]["x"], *read_back, "{after:#}");
}

#[test]
fn failed_update_exports_provider_read_back_instead_of_desired_value() {
    failed_update(false);
}

#[test]
fn saved_plan_failed_update_preserves_previous_exports() {
    failed_update(true);
}

#[test]
fn refresh_does_not_resolve_module_output_from_uncreated_resource() {
    let scenario = Scenario::new();
    assert_success(&scenario.apply());
    scenario.write_module("cfg");
    assert_success(&scenario.run(&["init", "."]));

    let output = scenario.run(&["state", "refresh", "."]);

    scenario.assert_unwritten(&output);
}

#[test]
fn failed_update_resolves_module_output_from_provider_observation() {
    let scenario = Scenario::new();
    scenario.write_module("old");
    assert_success(&scenario.run(&["init", "."]));
    assert_success(&scenario.apply());
    scenario.write_module("new");

    let output = scenario
        .command()
        .env("CARINA_MOCK_UPDATE_FAIL_FOR", "*")
        .args(["apply", "--auto-approve", "."])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1), "{}", output_text(&output));
    assert!(
        !output_text(&output).contains("export x not written"),
        "{}",
        output_text(&output),
    );
    let state = scenario.assert_existing_saved(&output);
    assert_eq!(state["exports"]["x"], "old", "{state:#}");
}

fn ignored_attribute_keeps_resource_input_authored(saved: bool) {
    let scenario = Scenario::new();
    scenario.write_ignored_resource("original", "");
    assert_success(&scenario.apply());
    scenario.write_ignored_resource(
        "edited",
        "let s = mock.test.resource { name = \"s\" comment = r.comment }\n",
    );

    let output = if saved {
        scenario.apply_saved()
    } else {
        scenario.apply()
    };

    assert_success(&output);
    let state = scenario.state();
    let provider: Value =
        serde_json::from_slice(&fs::read(scenario.project.join("mock-state.json")).unwrap())
            .unwrap();
    let identifier = resource(&state, "s")["current"]["identifier"]
        .as_str()
        .unwrap();
    assert_eq!(
        provider["states"][identifier]["comment"], "edited",
        "a dependent provider input must retain its authored value: {provider:#}",
    );
    assert_eq!(state["exports"]["value"], "original", "{state:#}");
}

#[test]
fn ignored_attribute_keeps_live_resource_input_authored_and_export_observed() {
    ignored_attribute_keeps_resource_input_authored(false);
}

#[test]
fn ignored_attribute_keeps_saved_plan_resource_input_authored_and_export_observed() {
    ignored_attribute_keeps_resource_input_authored(true);
}

#[test]
fn ignored_attribute_keeps_saved_plan_module_constraint_authored() {
    let scenario = Scenario::new();
    scenario.write_ignored_resource("original", "");
    assert_success(&scenario.apply());
    for (module, source) in [
        (
            "forward",
            "arguments { v: String }\nattributes { value: String = v }\n",
        ),
        (
            "check",
            "arguments { v: String\nrequire v == \"edited\", \"expected edited\" }\n",
        ),
    ] {
        let directory = scenario.project.join(module);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("main.crn"), source).unwrap();
    }
    scenario.write_ignored_resource(
        "edited",
        "let forward = use { source = \"./forward\" }\n\
         let check = use { source = \"./check\" }\n\
         let f = forward { v = r.comment }\n\
         let checked = check { v = f.value }\n",
    );
    assert_success(&scenario.run(&["init", "."]));

    let output = scenario.apply_saved();

    assert_success(&output);
    assert_eq!(scenario.state()["exports"]["value"], "original");
}
