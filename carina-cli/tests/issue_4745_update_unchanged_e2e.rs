//! Measure apply-time patch augmentation on existing prefix-named resources.

use std::fs;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Scenario(TempDir);

impl Scenario {
    fn new() -> Self {
        let scenario = Self(tempfile::tempdir().unwrap());
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write(
            "backend.crn",
            "backend local { path = \"carina.state.json\" }\n",
        );
        scenario.configuration("one", "k1");
        scenario
    }

    fn write(&self, name: &str, value: &str) {
        fs::write(self.0.path().join(name), value).unwrap();
    }

    fn configuration(&self, version: &str, replacement_key: &str) {
        self.write(
            "upstream.crn",
            &format!(
                "let upstream = mock.test.resource {{ name_prefix = \"u-\" replacement_key = \"{replacement_key}\" }}\n"
            ),
        );
        self.write(
            "main.crn",
            &format!(
                r#"let existing = mock.test.resource {{
  name_prefix = "a-"
  tags = {{ version = "{version}" }}
}}
let consumer = mock.test.resource {{
  name_prefix = "d-"
  comment = upstream.name
  tags = {{ version = "{version}" }}
}}
"#
            ),
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        let output = command
            .current_dir(self.0.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.0.path().join("mock-state.json"),
            )
            .env(
                "CARINA_MOCK_UPDATE_PATCH_LOG",
                self.0.path().join("patches.jsonl"),
            )
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", render(&output));
        output
    }

    fn json(&self, name: &str) -> Value {
        serde_json::from_slice(&fs::read(self.0.path().join(name)).unwrap()).unwrap()
    }
}

fn render(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn measure_update(saved: bool) {
    let scenario = Scenario::new();
    scenario.run(&["init", "."]);
    scenario.run(&["apply", "--auto-approve", "."]);
    let before = scenario.json("carina.state.json");
    scenario.configuration("two", "k2");

    let preview = scenario.run(&["plan", "--out", "update.plan.json", "."]);
    let preview = render(&preview);
    assert!(preview.contains("2 to change"), "{preview}");
    assert!(!preview.contains("name: (secret)"), "{preview}");
    let output = scenario.run(&["plan", "--json", "."]);
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut updates = 0;
    for effect in plan["plan"]["effects"].as_array().unwrap() {
        let Some(update) = effect.get("Update") else {
            continue;
        };
        updates += 1;
        let identity = update["to"]["id"]["identity"].as_str().unwrap();
        let mut keys: Vec<_> = update["changed_attributes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key.as_str().unwrap())
            .collect();
        keys.sort_unstable();
        let expected = if identity == "existing" {
            vec!["tags"]
        } else {
            vec!["comment", "tags"]
        };
        assert_eq!(keys, expected);
        let attrs = &update["to"]["attributes"];
        assert!(attrs["name"].get("String").is_some());
        eprintln!(
            "MEASURE saved={saved} Update {identity}: plan keys={keys:?}; to attributes={attrs}"
        );
    }
    assert_eq!(updates, 2);
    eprintln!("MEASURE saved={saved} plan display:\n{preview}");

    scenario.run(&[
        "apply",
        "--auto-approve",
        if saved { "update.plan.json" } else { "." },
    ]);
    let patches = fs::read_to_string(scenario.0.path().join("patches.jsonl")).unwrap();
    let mut count = 0;
    for line in patches.lines() {
        let patch: Value = serde_json::from_str(line).unwrap();
        let resource = patch["resource"].as_str().unwrap();
        let mut keys: Vec<_> = patch["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|op| op["key"].as_str().unwrap())
            .collect();
        keys.sort_unstable();
        let expected = if resource.ends_with(".existing") {
            vec!["tags"]
        } else {
            vec!["comment", "tags"]
        };
        assert_eq!(keys, expected);
        eprintln!("MEASURE saved={saved} {resource}: patch keys={keys:?}");
        count += 1;
    }
    assert_eq!(count, 2);
    let after = scenario.json("carina.state.json");
    for identity in ["existing", "consumer"] {
        let attrs = |state: &Value| {
            state["resources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["identity"] == identity)
                .unwrap()["current"]["attributes"]
                .clone()
        };
        assert_eq!(attrs(&before)["name"], attrs(&after)["name"]);
        assert_eq!(attrs(&after)["tags"]["version"], "two");
    }
    assert!(render(&scenario.run(&["plan", "."])).contains("No changes."));
}

#[test]
fn issue_4745_existing_prefix_update_live_patch_keys() {
    measure_update(false);
}

#[test]
fn issue_4745_existing_prefix_update_saved_patch_keys() {
    measure_update(true);
}
