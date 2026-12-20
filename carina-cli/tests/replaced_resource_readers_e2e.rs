//! Readers see the planned generation of a replaced resource (#4734, #4735).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn replacing(case: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
        };
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/replaced_resource_readers")
            .join(case);
        for entry in fs::read_dir(&fixture).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), scenario.project.join(entry.file_name())).unwrap();
        }
        if case == "I_known_read" {
            fs::write(
                scenario.project.join("mock-state.json"),
                serde_json::to_vec(&json!({
                    "version": 3, "states": {},
                    "data_sources": {"iam.Roles.lookup": {"names": ["pa-"]}}
                }))
                .unwrap(),
            )
            .unwrap();
        }
        scenario.carina(&["init", "."]);
        scenario.carina(&["apply", "--auto-approve", "."]);
        scenario.assert_converged();
        for file in ["main.crn", "reader.crn"] {
            let changed = fixture.join(format!("{file}.v2"));
            if changed.exists() {
                fs::copy(changed, scenario.project.join(file)).unwrap();
            }
        }
        fs::write(scenario.project.join("operations.log"), "").unwrap();
        scenario
    }

    fn carina(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        let output = command
            .current_dir(&self.project)
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .env("NO_COLOR", "1")
            .env("REPLACED_READER_COMMENT", "pa-")
            .env_remove("CLICOLOR_FORCE")
            .args(args)
            .output()
            .expect("run carina");
        assert!(
            output.status.success(),
            "carina {} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    fn attrs(&self, identity: &str) -> Value {
        let state: Value =
            serde_json::from_slice(&fs::read(self.project.join("carina.state.json")).unwrap())
                .unwrap();
        state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| {
                row["identity"] == identity
                    || (row["binding"].is_null()
                        && row["current"]["attributes"]["name"] == identity)
            })
            .unwrap_or_else(|| panic!("missing {identity}: {state:#}"))["current"]["attributes"]
            .clone()
    }

    fn assert_converged(&self) {
        let output = self.carina(&["plan", "."]);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("No changes. Infrastructure is up-to-date."),
            "{text}"
        );
    }

    fn assert_operations(&self, expected: &[&str]) {
        let operations = fs::read_to_string(self.project.join("operations.log")).unwrap();
        let mutations = operations
            .lines()
            .filter(|line| !line.starts_with("read "))
            .collect::<Vec<_>>();
        assert_eq!(mutations, expected, "{operations}");
    }
}

fn effects(plan: &Value) -> &[Value] {
    plan["plan"]["effects"].as_array().unwrap()
}

fn reader_effect<'a>(plan: &'a Value, kind: &str, identity: &str) -> Option<&'a Value> {
    effects(plan)
        .iter()
        .filter_map(|effect| effect.get(kind))
        .find(|effect| {
            let resource = if kind == "Update" {
                &effect["to"]
            } else {
                effect
            };
            resource["id"]["identity"] == identity
        })
}

fn assert_reader_plan(plan: &Value, case: &str) {
    match case {
        "A_named_prefix" | "B_named_comment" | "C_anonymous" | "H_known_expression"
        | "I_known_read" => {
            assert_eq!(
                effects(plan)
                    .iter()
                    .filter(|effect| effect.get("Read").is_none())
                    .count(),
                2,
                "only cert is replaced: {plan:#}"
            );
            assert!(reader_effect(plan, "Update", "z").is_none(), "{plan:#}");
        }
        "D_provider_decided" | "E_changed_written" => {
            let update = reader_effect(plan, "Update", "z")
                .unwrap_or_else(|| panic!("missing reader Update: {plan:#}"));
            assert_eq!(update["changed_attributes"], json!(["comment"]), "{plan:#}");
            let expected = if case == "D_provider_decided" {
                json!({"ResourceRef": {"path": {"binding": "cert", "attribute": "identifier"}}})
            } else {
                json!({"String": "pb-"})
            };
            assert_eq!(update["to"]["attributes"]["comment"], expected, "{plan:#}");
        }
        "F_new_provider_decided" | "G_new_written" => {
            let create = reader_effect(plan, "Create", "dist")
                .unwrap_or_else(|| panic!("missing reader Create: {plan:#}"));
            assert!(reader_effect(plan, "Update", "dist").is_none(), "{plan:#}");
            let (attribute, expected) = if case == "F_new_provider_decided" {
                (
                    "replacement_key",
                    json!({"ResourceRef": {"path": {"binding": "cert", "attribute": "identifier"}}}),
                )
            } else {
                ("comment", json!({"String": "pa-"}))
            };
            assert_eq!(create["attributes"][attribute], expected, "{plan:#}");
        }
        _ => panic!("unknown fixture {case}"),
    }
}

fn check(case: &str, saved: bool) {
    let scenario = Scenario::replacing(case);
    let old_identifier = scenario.attrs("cert")["identifier"].clone();
    let old_name = if case == "A_named_prefix" {
        Some(scenario.attrs("z")["name"].clone())
    } else {
        None
    };
    let output = scenario.carina(&["plan", "."]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("+/- mock.test.resource cert"), "{text}");
    match case {
        "A_named_prefix" | "B_named_comment" | "C_anonymous" | "H_known_expression"
        | "I_known_read" => {
            assert!(
                !text.contains("~ mock.test.resource z"),
                "unchanged reader: {text}"
            );
        }
        "D_provider_decided" => {
            assert!(text.contains("~ mock.test.resource z"), "{text}");
            assert!(text.contains("→ cert.identifier"), "{text}");
        }
        "E_changed_written" => {
            assert!(text.contains("~ mock.test.resource z"), "{text}");
            assert!(text.contains("comment: 'pa-' → 'pb-'"), "{text}");
        }
        "F_new_provider_decided" => {
            assert!(text.contains("+ mock.test.resource dist"), "{text}");
            assert!(text.contains("replacement_key: cert.identifier"), "{text}");
            assert!(
                !text.contains(&format!(
                    "replacement_key: '{}'",
                    old_identifier.as_str().unwrap()
                )),
                "{text}"
            );
        }
        "G_new_written" => {
            assert!(text.contains("+ mock.test.resource dist"), "{text}");
            assert!(text.contains("comment: 'pa-'"), "{text}");
        }
        _ => unreachable!(),
    }
    let json_output = scenario.carina(&["plan", "--json", "."]);
    let plan: Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_reader_plan(&plan, case);

    if saved {
        scenario.carina(&["plan", "--out", "change.plan", "."]);
        let plan: Value =
            serde_json::from_slice(&fs::read(scenario.project.join("change.plan")).unwrap())
                .unwrap();
        assert_reader_plan(&plan, case);
        scenario.carina(&["apply", "change.plan", "--auto-approve"]);
    } else {
        scenario.carina(&["apply", "--auto-approve", "."]);
    }

    let expected = match case {
        "A_named_prefix" | "B_named_comment" | "C_anonymous" | "H_known_expression"
        | "I_known_read" => {
            vec!["create test.resource.cert", "delete test.resource.cert"]
        }
        "D_provider_decided" | "E_changed_written" => vec![
            "create test.resource.cert",
            "update test.resource.z",
            "delete test.resource.cert",
        ],
        _ => vec![
            "create test.resource.cert",
            "create test.resource.dist",
            "delete test.resource.cert",
        ],
    };
    scenario.assert_operations(&expected);
    let cert = scenario.attrs("cert");
    assert_ne!(
        cert["identifier"], old_identifier,
        "replacement must rotate identifier"
    );
    match case {
        "A_named_prefix" => assert_eq!(scenario.attrs("z")["name"], old_name.unwrap()),
        "B_named_comment" | "C_anonymous" | "H_known_expression" | "I_known_read" => {
            assert_eq!(scenario.attrs("z")["comment"], "pa-")
        }
        "D_provider_decided" => assert_eq!(scenario.attrs("z")["comment"], cert["identifier"]),
        "E_changed_written" => assert_eq!(scenario.attrs("z")["comment"], "pb-"),
        "F_new_provider_decided" => assert_eq!(
            scenario.attrs("dist")["replacement_key"],
            cert["identifier"]
        ),
        "G_new_written" => assert_eq!(scenario.attrs("dist")["comment"], "pa-"),
        _ => unreachable!(),
    }
    scenario.assert_converged();
}

macro_rules! reader_case {
    ($name:ident, $case:literal, $saved:literal) => {
        #[test]
        fn $name() {
            check($case, $saved);
        }
    };
}

reader_case!(replaced_reader_named_prefix_live, "A_named_prefix", false);
reader_case!(replaced_reader_named_prefix_saved, "A_named_prefix", true);
reader_case!(replaced_reader_named_comment_live, "B_named_comment", false);
reader_case!(replaced_reader_named_comment_saved, "B_named_comment", true);
reader_case!(replaced_reader_anonymous_live, "C_anonymous", false);
reader_case!(replaced_reader_anonymous_saved, "C_anonymous", true);
reader_case!(
    replaced_reader_provider_decided_live,
    "D_provider_decided",
    false
);
reader_case!(
    replaced_reader_provider_decided_saved,
    "D_provider_decided",
    true
);
reader_case!(
    replaced_reader_changed_written_live,
    "E_changed_written",
    false
);
reader_case!(
    replaced_reader_changed_written_saved,
    "E_changed_written",
    true
);
reader_case!(
    replaced_reader_new_provider_decided_live,
    "F_new_provider_decided",
    false
);
reader_case!(
    replaced_reader_new_provider_decided_saved,
    "F_new_provider_decided",
    true
);
reader_case!(replaced_reader_new_written_live, "G_new_written", false);
reader_case!(replaced_reader_new_written_saved, "G_new_written", true);

reader_case!(
    replaced_reader_known_expression_live,
    "H_known_expression",
    false
);
reader_case!(
    replaced_reader_known_expression_saved,
    "H_known_expression",
    true
);

reader_case!(replaced_reader_known_read_live, "I_known_read", false);
reader_case!(replaced_reader_known_read_saved, "I_known_read", true);
