//! Prefix-generation replacement control and known limitations (#4704, #4705).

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
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_owned();
        fs::write(
            project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\nprovider mock {}\n",
        )
        .unwrap();
        Self {
            _temp: temp,
            project,
        }
    }

    fn write(&self, replacement_key: &str, reference: &str) {
        let wait = if reference == "ready" {
            "let ready = wait r { until = r.comment == \"ready\" }\n"
        } else {
            ""
        };
        fs::write(
            self.project.join("main.crn"),
            format!(
                r#"let r = mock.test.resource {{
  name_prefix = "a-"
  replacement_key = "{replacement_key}"
  comment = "ready"
  directives {{ create_before_destroy = true }}
}}

{wait}
let e = mock.test.resource {{
  name = "e"
  comment = {reference}.name
}}
"#,
            ),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let output = self.run_unchecked(args);
        assert!(output.status.success(), "{}", render(&output));
        output
    }

    fn run_unchecked(&self, args: &[&str]) -> Output {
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

    fn attrs(&self, identity: &str) -> Value {
        self.read("carina.state.json")["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == identity)
            .unwrap()["current"]["attributes"]
            .clone()
    }
}

fn render(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn rotation(reference: &str) {
    let scenario = Scenario::new();
    scenario.write("k1", reference);
    scenario.run(&["init", "."]);
    scenario.run(&["validate", "."]);
    scenario.run(&["apply", "--auto-approve", "."]);
    let before = scenario.attrs("r");
    assert_eq!(scenario.attrs("e")["comment"], before["name"]);

    scenario.write("k2", reference);
    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let plan = render(&scenario.run(&["plan", "."]));
    assert!(plan.contains("+/- mock.test.resource r "), "{plan}");

    // Collect all regression failures so a RED run also measures stale apply
    // state and the extra update in the following plan.
    let mut failures = Vec::new();
    if !plan
        .lines()
        .any(|line| line.trim_end().ends_with("~ mock.test.resource e"))
    {
        failures.push(format!("dependent update missing from plan:\n{plan}"));
    }
    // Both the direct-reference control and the alias use the same display
    // form, retaining the authored reference to the pending generation.
    let expected = format!(
        "comment: '{}' → {reference}.name",
        before["name"].as_str().unwrap()
    );
    if !plan.lines().any(|line| line.trim() == expected) {
        failures.push(format!("missing {expected:?}:\n{plan}"));
    }

    scenario.run(&["apply", "--auto-approve", "."]);
    let after = scenario.attrs("r");
    let dependent = scenario.attrs("e");
    let provider = scenario.read("mock-provider-state.json");
    eprintln!(
        "MEASURE reference={reference}: before={before}, after={after}, dependent={dependent}, provider={provider}"
    );
    assert_ne!(after["name"], before["name"]);
    assert_eq!(after["replacement_key"], "k2");
    if dependent["comment"] != after["name"] {
        failures.push(format!(
            "dependent comment must equal the new generation: r={after}, e={dependent}"
        ));
    }
    let provider_dependent = provider["states"]
        .as_object()
        .unwrap()
        .values()
        .find(|attributes| attributes["name"] == "e")
        .unwrap();
    if provider_dependent["comment"] != after["name"] {
        failures.push(format!(
            "provider dependent comment must equal the new generation: {provider}"
        ));
    }
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    eprintln!("MEASURE replacement operations:\n{operations}");
    assert!(
        operations.find("create ").unwrap() < operations.find("delete ").unwrap(),
        "{operations}"
    );
    let next_plan = render(&scenario.run(&["plan", "."]));
    if !next_plan.contains("No changes.") {
        failures.push(format!("next plan must be clean:\n{next_plan}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn direct_reference_updates_dependent_in_same_apply_control() {
    rotation("r");
}

#[test]
fn wait_alias_dependent_needs_second_apply_known_limitation_4705() {
    // #4705: replacement cascades do not follow wait aliases.
    // The dependent is updated on the second apply after the target rotates.
    let scenario = Scenario::new();
    scenario.write("k1", "ready");
    scenario.run(&["init", "."]);
    scenario.run(&["validate", "."]);
    scenario.run(&["apply", "--auto-approve", "."]);
    let before = scenario.attrs("r");
    assert_eq!(scenario.attrs("e")["comment"], before["name"]);

    scenario.write("k2", "ready");
    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let plan = render(&scenario.run(&["plan", "."]));
    assert!(
        plan.contains("+/- mock.test.resource r (must be replaced, create before destroy)"),
        "{plan}"
    );
    assert!(!plan.contains("~ mock.test.resource e"), "{plan}");
    assert!(
        plan.contains("Plan: 0 to add, 0 to change, 1 to replace, 0 to destroy."),
        "{plan}"
    );

    let apply = render(&scenario.run(&["apply", "--auto-approve", "."]));
    assert!(
        apply.contains("Apply complete! 2 changes applied."),
        "{apply}"
    );
    let after = scenario.attrs("r");
    assert_ne!(after["name"], before["name"]);
    assert_eq!(after["replacement_key"], "k2");
    assert_eq!(scenario.attrs("e")["comment"], before["name"]);
    let provider = scenario.read("mock-provider-state.json");
    let provider_dependent = provider["states"]
        .as_object()
        .unwrap()
        .values()
        .find(|attributes| attributes["name"] == "e")
        .unwrap();
    assert_eq!(
        provider_dependent["comment"], before["name"],
        "{provider:#}"
    );
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    eprintln!("MEASURE #4705 replacement operations:\n{operations}");
    let mutations: Vec<_> = operations
        .lines()
        .filter(|line| !line.starts_with("read "))
        .collect();
    assert_eq!(
        mutations,
        ["create test.resource.r", "delete test.resource.r"],
        "{operations}"
    );

    let next_plan = render(&scenario.run(&["plan", "."]));
    assert!(next_plan.contains("~ mock.test.resource e"), "{next_plan}");
    let expected = format!(
        "comment: '{}' → '{}'",
        before["name"].as_str().unwrap(),
        after["name"].as_str().unwrap()
    );
    assert!(
        next_plan.lines().any(|line| line.trim() == expected),
        "{next_plan}"
    );
    assert!(
        next_plan.contains("Plan: 0 to add, 1 to change, 0 to destroy."),
        "{next_plan}"
    );

    let second_apply = render(&scenario.run(&["apply", "--auto-approve", "."]));
    assert!(
        second_apply.contains("Apply complete! 1 changes applied."),
        "{second_apply}"
    );
    assert_eq!(scenario.attrs("r"), after);
    assert_eq!(scenario.attrs("e")["comment"], after["name"]);
    let provider = scenario.read("mock-provider-state.json");
    let provider_dependent = provider["states"]
        .as_object()
        .unwrap()
        .values()
        .find(|attributes| attributes["name"] == "e")
        .unwrap();
    assert_eq!(provider_dependent["comment"], after["name"], "{provider:#}");
    let final_plan = render(&scenario.run(&["plan", "."]));
    assert!(
        final_plan.contains("No changes. Infrastructure is up-to-date."),
        "{final_plan}"
    );
}

#[test]
fn dependent_export_needs_second_apply_after_rotation_known_limitation_4704() {
    // #4704: post-rotation exports read the dependent's previous generation.
    let scenario = Scenario::new();
    let source = r#"let r = mock.test.resource {
  name_prefix = "a-"
  replacement_key = "k1"
  directives { create_before_destroy = true }
}

let d = mock.test.resource {
  name = "d"
  comment = r.name
}

exports { dc: String = d.comment }
"#;
    fs::write(scenario.project.join("main.crn"), source).unwrap();
    scenario.run(&["init", "."]);
    scenario.run(&["apply", "--auto-approve", "."]);
    let before = scenario.attrs("r");
    let name = before["name"].as_str().unwrap();
    let suffix = name.strip_prefix("a-").unwrap();
    assert_eq!(suffix.len(), 8, "{name}");
    assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()), "{name}");
    let dependent = scenario.attrs("d");
    let state = scenario.read("carina.state.json");
    assert_eq!(dependent["comment"], before["name"]);
    assert_eq!(state["exports"]["dc"], dependent["comment"], "{state:#}");
    let first_plan = render(&scenario.run(&["plan", "."]));
    assert!(first_plan.contains("No changes."), "{first_plan}");

    fs::write(
        scenario.project.join("main.crn"),
        source.replace("k1", "k2"),
    )
    .unwrap();
    scenario.run(&["apply", "--auto-approve", "."]);
    let after = scenario.attrs("r");
    let state = scenario.read("carina.state.json");
    assert_ne!(after["name"], before["name"]);
    assert_eq!(after["replacement_key"], "k2");
    assert_eq!(scenario.attrs("d")["comment"], after["name"]);
    assert_eq!(state["exports"]["dc"], before["name"], "{state:#}");
    eprintln!(
        "MEASURE #4704 old={before}, new={after}, dependent={}, exports={}",
        scenario.attrs("d"),
        state["exports"]
    );

    let next_plan = render(&scenario.run(&["plan", "."]));
    let expected = format!(
        "~ dc: String = '{}' → '{}'",
        before["name"].as_str().unwrap(),
        after["name"].as_str().unwrap()
    );
    assert!(
        next_plan.lines().any(|line| line.trim() == expected),
        "{next_plan}"
    );
    assert!(
        next_plan.contains("Plan: 0 to add, 0 to change, 0 to destroy, 1 export change(s)."),
        "{next_plan}"
    );

    scenario.run(&["apply", "--auto-approve", "."]);
    assert_eq!(scenario.attrs("r"), after);
    assert_eq!(scenario.attrs("d")["comment"], after["name"]);
    let state = scenario.read("carina.state.json");
    assert_eq!(state["exports"]["dc"], after["name"], "{state:#}");
    let final_plan = render(&scenario.run(&["plan", "."]));
    assert!(final_plan.contains("No changes."), "{final_plan}");
}
