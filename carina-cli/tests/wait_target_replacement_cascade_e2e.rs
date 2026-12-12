//! Replacement cascades must follow wait bindings to their managed targets (#4705).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

const INITIAL_MAIN: &str = r#"let validation = mock.test.resource {
  name = "validation"
}

let cert = mock.test.resource {
  name_prefix     = "certa-"
  comment         = "ready"
  replacement_key = "k1"
}

let cert_issued = wait cert {
  until      = cert.comment == "ready"
  depends_on = [validation]
  timeout    = 75min
}
"#;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn applied(main: &str, reference: &str) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
        };
        fs::write(scenario.project.join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(
            scenario.project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        fs::write(scenario.project.join("main.crn"), main).unwrap();
        fs::write(
            scenario.project.join("dist.crn"),
            format!(
                "let dist = mock.test.resource {{\n  name = \"dist\"\n  comment = {reference}.identifier\n}}\n"
            ),
        )
        .unwrap();
        scenario.carina(&["init", "."]);
        scenario.carina(&["apply", "--auto-approve", "."]);
        scenario
    }

    fn replacing(reference: &str) -> Self {
        let scenario = Self::applied(INITIAL_MAIN, reference);
        let cert = scenario.attrs("cert");
        assert!(cert["identifier"].as_str().unwrap().starts_with("certa-"));
        assert_eq!(scenario.attrs("dist")["comment"], cert["identifier"]);

        fs::write(
            scenario.project.join("main.crn"),
            INITIAL_MAIN.replace("certa-", "certb-").replace("k1", "k2"),
        )
        .unwrap();
        fs::write(scenario.project.join("operations.log"), "").unwrap();
        scenario
    }

    fn carina(&self, args: &[&str]) -> Output {
        let output = self.carina_unchecked(args);
        assert!(
            output.status.success(),
            "carina {} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    fn carina_unchecked(&self, args: &[&str]) -> Output {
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
                self.project.join("mock-provider-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .args(args)
            .output()
            .expect("run carina")
    }

    fn attrs(&self, identity: &str) -> Value {
        let state: Value =
            serde_json::from_slice(&fs::read(self.project.join("carina.state.json")).unwrap())
                .unwrap();
        state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == identity)
            .unwrap()["current"]["attributes"]
            .clone()
    }

    fn assert_plan_shape(&self, reference: &str) {
        let plan = self.carina(&["plan", "."]);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        assert!(
            stdout.lines().any(|line| {
                line.contains("+/- mock.test.resource cert")
                    && line.contains("create before destroy")
            }),
            "{stdout}"
        );
        assert!(
            stdout
                .lines()
                .any(|line| line.trim_end().ends_with("~ mock.test.resource dist")),
            "{stdout}"
        );
        let expected = format!(
            "comment: '{}' → {reference}.identifier",
            self.attrs("cert")["identifier"].as_str().unwrap()
        );
        assert!(
            stdout.lines().any(|line| {
                line.trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, '│' | '├' | '└' | '─')
                }) == expected
            }),
            "missing {expected:?}:\n{stdout}"
        );
    }

    fn assert_rotation_applied(&self, apply: &Output, old_identifier: &Value) {
        let operations = fs::read_to_string(self.project.join("operations.log")).unwrap();
        let mutations: Vec<_> = operations
            .lines()
            .filter(|line| !line.starts_with("read "))
            .collect();
        assert_eq!(
            mutations,
            [
                "create test.resource.cert",
                "update test.resource.dist",
                "delete test.resource.cert",
            ],
            "{operations}"
        );

        let stdout = String::from_utf8_lossy(&apply.stdout);
        let completed = |label| {
            stdout
                .lines()
                .position(|line| line.trim_start().starts_with(label))
                .unwrap_or_else(|| panic!("missing {label:?}:\n{stdout}"))
        };
        let create = completed("✓ Create mock.test.resource cert");
        let wait = completed("✓ Wait cert_issued");
        let update = completed("✓ Update mock.test.resource dist");
        assert!(create < wait && wait < update, "{stdout}");

        let cert = self.attrs("cert");
        assert_ne!(&cert["identifier"], old_identifier);
        assert!(cert["identifier"].as_str().unwrap().starts_with("certb-"));
        assert_eq!(self.attrs("dist")["comment"], cert["identifier"]);
        let plan = self.carina(&["plan", "."]);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        assert!(
            stdout.contains("No changes. Infrastructure is up-to-date."),
            "{stdout}"
        );
    }
}

#[test]
fn wait_target_replacement_plain_plan_cascades_to_consumer() {
    Scenario::replacing("cert_issued").assert_plan_shape("cert_issued");
}

#[test]
fn wait_target_replacement_json_plan_cascades_to_consumer() {
    let scenario = Scenario::replacing("cert_issued");
    let output = scenario.carina(&["plan", "--json", "."]);
    let json: Value = serde_json::from_slice(&output.stdout).expect("parse plan JSON");
    let plan = &json["plan"];
    let effects = plan["effects"].as_array().expect("plan effects");
    let replacement = plan["replace_display"]
        .as_array()
        .expect("replacement metadata")
        .iter()
        .find(|replacement| {
            let create = replacement["create_idx"].as_u64().unwrap() as usize;
            effects[create]["Create"]["id"]["identity"] == "cert"
        })
        .expect("cert replacement");
    assert_eq!(replacement["create_before_destroy"], true, "{json:#}");
    let delete = replacement["delete_idx"].as_u64().unwrap() as usize;
    assert_eq!(effects[delete]["Delete"]["id"]["identity"], "cert");
    let update = effects
        .iter()
        .filter_map(|effect| effect.get("Update"))
        .find(|update| update["to"]["id"]["identity"] == "dist")
        .unwrap_or_else(|| panic!("dist must update in the same plan:\n{json:#}"));
    assert_eq!(update["changed_attributes"], serde_json::json!(["comment"]));
}

#[test]
fn wait_target_replacement_saved_plan_apply_updates_consumer_before_delete() {
    let scenario = Scenario::replacing("cert_issued");
    let old_identifier = scenario.attrs("cert")["identifier"].clone();
    scenario.carina(&["plan", "--out", "change.plan", "."]);
    let apply = scenario.carina(&["apply", "change.plan", "--auto-approve"]);
    scenario.assert_rotation_applied(&apply, &old_identifier);
}

#[test]
fn wait_target_replacement_live_apply_updates_consumer_before_delete() {
    let scenario = Scenario::replacing("cert_issued");
    let old_identifier = scenario.attrs("cert")["identifier"].clone();
    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    scenario.assert_rotation_applied(&apply, &old_identifier);
}

#[test]
fn direct_target_replacement_plan_cascades_to_consumer_control() {
    Scenario::replacing("cert").assert_plan_shape("cert");
}

#[test]
fn wait_and_direct_target_replacement_reject_unchanged_fixed_name() {
    let initial =
        INITIAL_MAIN.replace("name_prefix     = \"certa-\"", "name            = \"cert\"");
    for reference in ["cert_issued", "cert"] {
        let scenario = Scenario::applied(&initial, reference);
        fs::write(
            scenario.project.join("main.crn"),
            initial.replace("k1", "k2"),
        )
        .unwrap();

        let plan = scenario.carina_unchecked(&["plan", "."]);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        let stderr = String::from_utf8_lossy(&plan.stderr);
        assert!(
            !plan.status.success(),
            "plan with {reference}.identifier must reject the fixed-name replacement\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        for expected in [
            "must be replaced before it is deleted (create before destroy)",
            "refers to it",
        ] {
            assert!(
                stderr.contains(expected),
                "plan with {reference}.identifier is missing {expected:?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
        }
    }
}
