//! Pending prefix names must stay public when a resource contains a secret (#4745).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

const SECRET: &str = "issue-4745-secret-plaintext";
const MAP_ENTRY: &str = r#"mock.test.resource {
  name_prefix = "a-"
  tags = { Purpose = "p", SecretTag = secret("issue-4745-secret-plaintext") }
}
"#;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn new(main: &str) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project directory");
        let scenario = Self {
            project: temp.path().to_owned(),
            _temp: temp,
        };
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write(
            "backend.crn",
            "backend local { path = \"carina.state.json\" }\n",
        );
        scenario.write("main.crn", main);
        scenario
    }

    fn write(&self, file: &str, content: &str) {
        fs::write(self.project.join(file), content).expect("write fixture file");
    }

    fn carina(&self, args: &[&str]) -> Output {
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
                self.project.join("mock-state.json"),
            )
            .args(args)
            .output()
            .expect("run carina")
    }

    fn read_json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.project.join(file)).expect("read JSON file"))
            .expect("parse JSON file")
    }
}

fn render(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

#[derive(Default)]
struct Checks {
    failures: Vec<String>,
    context: Vec<String>,
}

impl Checks {
    fn check(&mut self, condition: bool, message: impl Into<String>) {
        if !condition {
            self.failures.push(message.into());
        }
    }

    fn output(&mut self, label: &str, output: &Output) -> String {
        let text = render(output);
        self.check(
            output.status.success(),
            format!("{label} must succeed, got {}", output.status),
        );
        self.check(
            !text.contains(SECRET),
            format!("{label} must never disclose secret plaintext"),
        );
        self.context.push(format!("{label}:\n{text}"));
        text
    }

    fn finish(self) {
        assert!(
            self.failures.is_empty(),
            "{}\n\n{}",
            self.failures.join("\n"),
            self.context.join("\n\n"),
        );
    }
}

// Collect failures so a bad preview still exercises apply and inspects final state.
fn round_trip(
    scenario: &Scenario,
    names: &[&str],
    secret_leaf: &str,
    public_leaves: &[&str],
    saved: bool,
) -> Checks {
    let mut checks = Checks::default();
    checks.output("carina init", &scenario.carina(&["init", "."]));
    let plan = scenario.carina(&["plan", "."]);
    let text = checks.output("carina plan", &plan);
    // A deleted resource can display the same public siblings as the new one.
    let mut in_create = false;
    let created = text
        .lines()
        .filter(|line| {
            if line.contains("mock.test.resource") {
                in_create = line.contains("+ mock.test.resource");
            }
            in_create
        })
        .collect::<Vec<_>>()
        .join("\n");
    let name_display = if names == ["a-fixed"] {
        "name: 'a-fixed'"
    } else {
        "name: (known after apply)"
    };
    for leaf in std::iter::once(name_display)
        .chain(std::iter::once(secret_leaf))
        .chain(public_leaves.iter().copied())
    {
        checks.check(
            created.matches(leaf).count() == names.len(),
            format!("plan must show {leaf} for each of {} creates", names.len()),
        );
    }
    checks.check(
        !created.contains("name: (secret)"),
        "plan must keep name public",
    );
    checks.check(
        created.matches("(secret)").count() == names.len(),
        "plan must redact only the secret leaf of each resource",
    );
    checks.check(
        text.contains(&format!("{} to add", names.len())),
        "plan must create the expected number of resources",
    );

    if saved {
        let output = scenario.carina(&["plan", "--json", "."]);
        checks.output("carina plan --json", &output);
        let plan: Value = serde_json::from_slice(&output.stdout).expect("parse JSON plan");
        let creates: Vec<_> = plan["plan"]["effects"]
            .as_array()
            .expect("JSON plan effects")
            .iter()
            .filter_map(|effect| effect.get("Create"))
            .collect();
        checks.check(creates.len() == 1, "JSON plan must contain one Create");
        for create in creates {
            let attrs = &create["attributes"];
            checks.check(
                attrs["name"].get("RedactedSecret").is_none()
                    && attrs["name"] == json!({"Unknown": {"PendingPrefixName": {"prefix": "a-"}}}),
                "JSON Create name must be a public PendingPrefixName, never RedactedSecret",
            );
            checks.check(
                attrs["tags"]["Map"]["Purpose"]
                    .get("RedactedSecret")
                    .is_none()
                    && attrs["tags"]["Map"]["Purpose"] == json!({"String": "p"}),
                "JSON Create tags.Purpose must remain public",
            );
            checks.check(
                attrs["tags"]["Map"]["SecretTag"]
                    .get("RedactedSecret")
                    .is_some(),
                "JSON Create tags.SecretTag must be RedactedSecret at the leaf only",
            );
        }
        checks.output(
            "carina plan --out",
            &scenario.carina(&["plan", "--out", "secret.plan.json", "."]),
        );
    }
    let apply = scenario.carina(&[
        "apply",
        "--auto-approve",
        if saved { "secret.plan.json" } else { "." },
    ]);
    checks.output("carina apply", &apply);

    // Read state even when apply fails: delete-then-failed-create must not go unnoticed.
    let state = if scenario.project.join("carina.state.json").exists() {
        scenario.read_json("carina.state.json")
    } else {
        checks.check(false, "apply must persist resource state");
        json!({"resources": []})
    };
    let resources = state["resources"].as_array().expect("state resources");
    checks.check(
        resources.len() == names.len(),
        format!(
            "final state must contain exactly {} resource(s), got {}",
            names.len(),
            resources.len(),
        ),
    );
    for expected in names {
        checks.check(
            resources.iter().any(|resource| {
                resource["current"]["attributes"]["name"]
                    .as_str()
                    .is_some_and(|name| {
                        if *expected == "a-fixed" {
                            name == *expected
                        } else {
                            name.starts_with(*expected)
                        }
                    })
            }),
            format!("final state must contain a resource named {expected}"),
        );
    }
    checks.context.push(format!("final state:\n{state:#}"));
    let replan = scenario.carina(&["plan", "."]);
    let text = checks.output("carina plan after apply", &replan);
    checks.check(text.contains("No changes."), "re-plan must say No changes");
    checks
}

#[test]
fn issue_4745_case_1_map_entry() {
    let scenario = Scenario::new(MAP_ENTRY);
    round_trip(
        &scenario,
        &["a-"],
        "SecretTag: (secret)",
        &["Purpose: 'p'"],
        false,
    )
    .finish();
}

#[test]
fn issue_4745_case_2_top_level() {
    let scenario = Scenario::new(
        r#"mock.test.resource {
  name_prefix = "a-"
  computed = secret("issue-4745-secret-plaintext")
}
"#,
    );
    round_trip(&scenario, &["a-"], "computed: (secret)", &[], false).finish();
}

#[test]
fn issue_4745_case_3_struct_field() {
    let scenario = Scenario::new(
        r#"mock.test.resource {
  name_prefix = "a-"
  lifecycle_configuration = { transition = { storage_class = secret("issue-4745-secret-plaintext") } }
}
"#,
    );
    round_trip(&scenario, &["a-"], "storage_class: (secret)", &[], false).finish();
}

#[test]
fn issue_4745_case_9_for() {
    let scenario = Scenario::new(
        r#"for n in ["a", "b"] {
  mock.test.resource {
    name_prefix = "${n}-"
    tags = { SecretTag = secret("issue-4745-secret-plaintext") }
  }
}
"#,
    );
    round_trip(&scenario, &["a-", "b-"], "SecretTag: (secret)", &[], false).finish();
}

#[test]
fn issue_4745_case_11_module() {
    let scenario =
        Scenario::new("let m = use { source = './child' }\nlet inst = m { p = \"x\" }\n");
    fs::create_dir(scenario.project.join("child")).expect("create module directory");
    scenario.write("child/arguments.crn", "arguments {\n  p: String\n}\n");
    scenario.write("child/main.crn", &MAP_ENTRY.replace("\"a-\"", "\"m-\""));
    round_trip(
        &scenario,
        &["m-"],
        "SecretTag: (secret)",
        &["Purpose: 'p'"],
        false,
    )
    .finish();
}

#[test]
fn issue_4745_case_12_default_tags() {
    let scenario = Scenario::new(MAP_ENTRY);
    scenario.write(
        "providers.crn",
        "provider mock {\n  default_tags = { Env = \"dev\" }\n}\n",
    );
    round_trip(
        &scenario,
        &["a-"],
        "SecretTag: (secret)",
        &["Purpose: 'p'", "Env: 'dev'"],
        false,
    )
    .finish();
}

#[test]
fn issue_4745_case_13_saved_plan() {
    let scenario = Scenario::new(MAP_ENTRY);
    round_trip(
        &scenario,
        &["a-"],
        "SecretTag: (secret)",
        &["Purpose: 'p'"],
        true,
    )
    .finish();
}

#[test]
fn issue_4745_case_15_existing_resource() {
    let scenario = Scenario::new(
        r#"mock.test.resource {
  name_prefix = "a-"
  tags = { Purpose = "p" }
}
"#,
    );
    let mut setup = Checks::default();
    setup.output("initial carina init", &scenario.carina(&["init", "."]));
    setup.output(
        "initial carina apply",
        &scenario.carina(&["apply", "--auto-approve", "."]),
    );
    setup.finish();
    let before = scenario.read_json("carina.state.json");
    assert_eq!(before["resources"].as_array().unwrap().len(), 1);
    let old_name = before["resources"][0]["current"]["attributes"]["name"]
        .as_str()
        .expect("initial generated name");
    assert!(old_name.starts_with("a-"), "initial name: {old_name}");

    scenario.write("main.crn", &MAP_ENTRY.replace("\"a-\"", "\"b-\""));
    let mut checks = round_trip(
        &scenario,
        &["b-"],
        "SecretTag: (secret)",
        &["Purpose: 'p'"],
        false,
    );
    let plan = &checks.context[1];
    let deletes_old_and_creates_new = plan.contains("- mock.test.resource")
        && plan.contains("+ mock.test.resource")
        && plan.contains("1 to destroy");
    checks.check(
        deletes_old_and_creates_new,
        "plan must delete the old a- resource and create the new b- resource",
    );
    checks.finish();
}

#[test]
fn issue_4745_fixed_name_control() {
    let scenario = Scenario::new(&MAP_ENTRY.replace("name_prefix = \"a-\"", "name = \"a-fixed\""));
    round_trip(
        &scenario,
        &["a-fixed"],
        "SecretTag: (secret)",
        &["Purpose: 'p'"],
        false,
    )
    .finish();
}
