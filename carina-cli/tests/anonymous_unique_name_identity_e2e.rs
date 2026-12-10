//! Regression coverage for legacy identity migration after a permanent CBD name override.

use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create unique-name identity project");
        let project = temp.path().to_path_buf();
        fs::write(
            project.join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .expect("write backend");
        fs::write(project.join("providers.crn"), "provider mock {}\n").expect("write provider");
        let scenario = Self {
            mock_state: project.join("mock-provider-state.json"),
            project,
            _temp: temp,
        };
        scenario.write_resource("role-9774f418");
        scenario.seed_legacy_state();
        scenario
    }

    fn write_resource(&self, name: &str) {
        fs::write(
            self.project.join("main.crn"),
            format!(
                r#"mock.test.unique_identity {{
  name            = "{name}"
  replacement_key = "v2"
  directives {{
    create_before_destroy = true
  }}
}}
"#,
            ),
        )
        .expect("write resource");
    }

    fn carina(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .args(args)
            .output()
            .expect("run carina")
    }

    fn state_json(&self) -> Value {
        read_json(&self.project.join("carina.state.json"))
    }

    fn seed_legacy_state(&self) {
        let attributes = json!({"name": "role-9774f418", "replacement_key": "v2"});
        write_json(
            &self.project.join("carina.state.json"),
            &json!({
                "version": 21,
                "exports_version": 1,
                "carina_version": "0.17.0",
                "lineage": "issue-4677-legacy-anonymous-override",
                "serial": 1,
                "resources": [{
                    "provider": "mock",
                    "resource_type": "test.unique_identity",
                    "identity": legacy_identity(),
                    "binding": null,
                    "current": {
                        "kind": "applied",
                        "identifier": "legacy-role-provider-id",
                        "attributes": attributes,
                        "nested_write_only": {}
                    },
                    "directives": {
                        "create_before_destroy": true,
                        "force_delete": false,
                        "prevent_destroy": {"kind": "unspecified"}
                    },
                    "dependency_bindings": [],
                    "explicit": {"kind": "struct", "children": {
                        "name": {"kind": "leaf"},
                        "replacement_key": {"kind": "leaf"}
                    }},
                    "prefixes": {},
                    "name_overrides": {"name": {
                        "original_value": "role",
                        "temp_value": "role-9774f418"
                    }},
                    "protected": false
                }]
            }),
        );
        write_json(
            &self.mock_state,
            &json!({
                "version": 3,
                "states": {"legacy-role-provider-id": attributes},
                "data_sources": {}
            }),
        );
    }
}

fn legacy_identity() -> String {
    let values = BTreeMap::from([
        ("name", "String(\"role\")"),
        ("replacement_key", "String(\"v2\")"),
    ]);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (key, value) in values {
        key.hash(&mut hasher);
        value.hash(&mut hasher);
    }
    format!(
        "mock_test_unique_identity_{:08x}",
        hasher.finish() & 0xffff_ffff
    )
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(
        &fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display())),
    )
    .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn write_json(path: &Path, value: &Value) {
    fs::write(
        path,
        serde_json::to_vec_pretty(value).expect("serialize JSON fixture"),
    )
    .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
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
        "{label} failed\nstatus: {}\noutput:\n{}",
        output.status,
        output_text(output),
    );
}

#[test]
fn permanent_unique_name_override_still_matches_a_legacy_identity_row() {
    let scenario = Scenario::new();
    assert_success("carina init", &scenario.carina(&["init", "."]));
    let state = scenario.state_json();
    assert_eq!(state["version"], 21);
    let row = &state["resources"][0];
    let legacy_identity = legacy_identity();
    assert_eq!(row["identity"], legacy_identity);
    assert_eq!(row["name_overrides"]["name"]["original_value"], "role");
    assert_eq!(row["name_overrides"]["name"]["temp_value"], "role-9774f418");
    assert_eq!(row["current"]["attributes"]["name"], "role-9774f418");
    let provider_before = fs::read(&scenario.mock_state).unwrap();

    let plan = scenario.carina(&[
        "plan",
        "--refresh=false",
        "--out",
        "identity-migration.plan.json",
        ".",
    ]);
    assert_success("legacy identity migration plan", &plan);
    let saved = read_json(&scenario.project.join("identity-migration.plan.json"));
    let effects = saved["plan"]["effects"]
        .as_array()
        .expect("saved plan effects");
    assert_eq!(
        effects.len(),
        1,
        "expected only the address move: {effects:#?}"
    );
    let move_effect = effects[0]
        .get("Move")
        .unwrap_or_else(|| panic!("expected a Move effect: {effects:#?}"));
    assert_eq!(move_effect["from"]["identity"], legacy_identity);
    let current_identity = saved["sorted_resources"][0]["id"]["identity"]
        .as_str()
        .unwrap();
    assert_ne!(current_identity, legacy_identity);
    assert_eq!(move_effect["to"]["identity"], current_identity);

    assert_success(
        "identity migration apply",
        &scenario.carina(&[
            "apply",
            "--auto-approve",
            "--lock=false",
            "identity-migration.plan.json",
        ]),
    );
    let migrated = scenario.state_json();
    assert_eq!(migrated["resources"][0]["identity"], current_identity);
    assert_eq!(
        migrated["resources"][0]["current"]["identifier"],
        "legacy-role-provider-id"
    );
    assert_eq!(
        migrated["resources"][0]["current"]["attributes"],
        row["current"]["attributes"]
    );
    assert_eq!(fs::read(&scenario.mock_state).unwrap(), provider_before);
    let clean = scenario.carina(&["plan", "--refresh=false", "."]);
    assert_success("post-migration plan", &clean);
    assert!(
        output_text(&clean).contains("No changes. Infrastructure is up-to-date."),
        "the next plan must be clean:\n{}",
        output_text(&clean),
    );
}
