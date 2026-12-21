//! A changing explicit wait dependency gates every kind of reader (#4708).

use std::fs;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Clone, Copy, Debug)]
enum Target {
    Update,
    CreateBeforeDestroy,
    DestroyBeforeCreate,
    Move,
}

#[derive(Clone, Copy, Debug)]
enum Reader {
    Unchanged,
    Update,
    Replace,
    Read,
}

struct Scenario(TempDir);

fn text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn plan_errors(output: &Output) -> Vec<String> {
    let mut errors = Vec::<String>::new();
    for line in String::from_utf8_lossy(&output.stderr).lines() {
        if let Some(error) = line.strip_prefix("Error: ") {
            errors.push(error.to_string());
        } else if line.starts_with("  ")
            && let Some(error) = errors.last_mut()
        {
            error.push('\n');
            error.push_str(line);
        }
    }
    errors.retain(|error| !error.starts_with("plan failed with "));
    errors
}

fn assert_refresh_hint(output: &Output, command: &str) {
    let rendered = text(output);
    assert!(
        rendered.contains("mock.test.resource.v must be replaced before it is deleted"),
        "{rendered}"
    );
    let expected = format!(
        "  The dependency of mock.test.resource.e on mock.test.resource.v was recorded before dependency kinds existed; run `{command}` to record them, then plan again."
    );
    assert_eq!(
        rendered
            .lines()
            .filter(|line| line.contains("dependency kinds existed"))
            .collect::<Vec<_>>(),
        vec![expected.as_str()],
        "{rendered}"
    );
}

impl Scenario {
    fn new() -> Self {
        let scenario = Self(tempfile::tempdir().unwrap());
        scenario.write(
            "providers.crn",
            "provider mock {}\nbackend local { path = 'carina.state.json' }\n",
        );
        scenario.write(
            "mock.json",
            &json!({
                "version": 3, "states": {},
                "data_sources": {"iam.Roles.q": {"names": ["a"]}}
            })
            .to_string(),
        );
        scenario
    }

    fn applied(target: Target, reader: Reader) -> Self {
        let scenario = Self::new();
        scenario.configure(target, reader, false);
        scenario.run(&["init", "."]);
        scenario.run(&["apply", "--auto-approve", "."]);
        scenario
    }

    fn write(&self, name: &str, value: &str) {
        fs::write(self.0.path().join(name), value).unwrap();
    }

    fn json(&self, name: &str) -> Value {
        serde_json::from_slice(&fs::read(self.0.path().join(name)).unwrap()).unwrap()
    }

    fn configure(&self, target: Target, reader: Reader, changed: bool) {
        let key = if changed { "k2" } else { "k1" };
        let v = match target {
            Target::Update => format!("name = 'v' comment = '{}'", if changed { "b" } else { "a" }),
            Target::CreateBeforeDestroy => format!(
                "name_prefix = 'v-' replacement_key = '{key}' directives {{ create_before_destroy = true }}"
            ),
            Target::DestroyBeforeCreate => format!("name = 'v' replacement_key = '{key}'"),
            Target::Move => "name = 'v'".into(),
        };
        let binding = if changed && matches!(target, Target::Move) {
            "v2"
        } else {
            "v"
        };
        let moved = if changed && matches!(target, Target::Move) {
            "moved { from = mock.test.resource 'v' to = mock.test.resource 'v2' }\n"
        } else {
            ""
        };
        let reader_config = match reader {
            Reader::Read => "let q = read mock.iam.Roles { name_regex = ready.identifier }\nlet c = mock.test.resource { name = 'c' comment = q.names[0] }".into(),
            Reader::Unchanged | Reader::Update | Reader::Replace => format!(
                "let e = mock.test.resource {{ name = 'e' replacement_key = '{}' comment = ready.identifier {} }}",
                if changed && matches!(reader, Reader::Replace) { "x2" } else { "x1" },
                if changed && matches!(reader, Reader::Update) { "tags = { a = 'b' }" } else { "" },
            ),
        };
        self.write("main.crn", &format!("{moved}let {binding} = mock.test.resource {{ {v} }}\nlet r = mock.test.resource {{ name = 'r' comment = 'ready' }}\nlet ready = wait r {{ until = r.comment == 'ready' depends_on = [{binding}] }}\n{reader_config}\n"));
    }

    fn output(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(self.0.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", self.0.path().join("mock.json"))
            .env("CARINA_MOCK_OP_LOG", self.0.path().join("operations.log"))
            .args(args)
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let output = self.output(args);
        assert!(output.status.success(), "{args:?}:\n{}", text(&output));
        output
    }

    fn clear(&self) {
        self.write("operations.log", "");
    }

    fn operations(&self) -> String {
        fs::read_to_string(self.0.path().join("operations.log")).unwrap_or_default()
    }

    fn clean(&self) {
        let output = self.run(&["plan", "."]);
        assert!(
            text(&output).contains("No changes. Infrastructure is up-to-date."),
            "{}",
            text(&output)
        );
    }

    fn assert_order(&self, target: Target, reader: Reader, saved: bool) {
        let operations = self.operations();
        let mut expected = match (target, reader) {
            (Target::Update, _) => vec!["update test.resource.v"],
            (Target::CreateBeforeDestroy, Reader::Read) => {
                vec!["create test.resource.v", "delete test.resource.v"]
            }
            (Target::CreateBeforeDestroy, _) => vec!["create test.resource.v"],
            (Target::DestroyBeforeCreate, Reader::Replace) => vec![
                "delete test.resource.e",
                "delete test.resource.v",
                "create test.resource.v",
            ],
            (Target::DestroyBeforeCreate, _) => {
                vec!["delete test.resource.v", "create test.resource.v"]
            }
            (Target::Move, _) => vec![],
        };
        if !matches!(reader, Reader::Unchanged) && !matches!(target, Target::Move) {
            expected.push("read test.resource.r");
        }
        match reader {
            Reader::Unchanged => {}
            Reader::Update => expected.push("update test.resource.e"),
            Reader::Replace => {
                if !matches!(target, Target::DestroyBeforeCreate) {
                    expected.push("delete test.resource.e");
                }
                expected.push("create test.resource.e");
            }
            Reader::Read => {
                expected.push("read iam.Roles.q");
                expected.push("update test.resource.c");
            }
        }
        if matches!(target, Target::CreateBeforeDestroy) && !matches!(reader, Reader::Read) {
            expected.push("delete test.resource.v");
        }
        // Refresh/drift reads precede the first mutation. Every later r read is a wait poll.
        let all: Vec<_> = operations.lines().collect();
        let first = all
            .iter()
            .position(|line| !line.starts_with("read "))
            .unwrap();
        assert_eq!(
            &all[first..],
            expected,
            "{target:?} × {reader:?}, saved={saved}:\n{operations}"
        );
        if !matches!(reader, Reader::Read) {
            assert_eq!(
                all.iter()
                    .filter(|line| **line == "read test.resource.r")
                    .count(),
                1 + usize::from(
                    !matches!(reader, Reader::Unchanged) && !matches!(target, Target::Move)
                ),
                "one until check per changing apply, unused waits omitted:\n{operations}"
            );
        }
    }
}

fn managed(target: Target, reader: Reader) {
    for saved in [false, true] {
        let scenario = Scenario::applied(target, reader);
        scenario.configure(target, reader, true);
        let output = scenario.run(&["plan", "--json", "."]);
        let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
        let has_wait = plan["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect.get("Wait").is_some());
        assert_eq!(
            has_wait,
            !matches!(reader, Reader::Unchanged) && !matches!(target, Target::Move),
            "{plan:#}"
        );
        if saved {
            scenario.run(&["plan", "--out", "change.plan", "."]);
        }
        scenario.clear();
        let output = scenario.run(&[
            "apply",
            "--auto-approve",
            if saved { "change.plan" } else { "." },
        ]);
        assert_eq!(
            text(&output).contains("✓ Wait ready"),
            has_wait,
            "{}",
            text(&output)
        );
        scenario.assert_order(target, reader, saved);
        scenario.clean();
    }
}

macro_rules! managed_case {
    ($name:ident, $target:ident, $reader:ident) => {
        #[test]
        fn $name() {
            managed(Target::$target, Reader::$reader);
        }
    };
}
managed_case!(wait_depends_on_upd_none, Update, Unchanged);
managed_case!(wait_depends_on_upd_upd, Update, Update);
managed_case!(wait_depends_on_upd_rep, Update, Replace);
managed_case!(wait_depends_on_cbd_none, CreateBeforeDestroy, Unchanged);
managed_case!(wait_depends_on_cbd_upd, CreateBeforeDestroy, Update);
managed_case!(wait_depends_on_cbd_rep, CreateBeforeDestroy, Replace);
managed_case!(wait_depends_on_dbc_none, DestroyBeforeCreate, Unchanged);
managed_case!(wait_depends_on_dbc_upd, DestroyBeforeCreate, Update);
managed_case!(wait_depends_on_dbc_rep, DestroyBeforeCreate, Replace);
managed_case!(wait_depends_on_move_upd, Move, Update);

fn remove_explicit_dependency(wait_reference: bool) -> Scenario {
    let scenario = Scenario::new();
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, false);
    let config = fs::read_to_string(scenario.0.path().join("main.crn")).unwrap();
    let config = config.replace(
        "replacement_key = 'x1'",
        "replacement_key = 'x1' directives { depends_on = [v] }",
    );
    let config = if wait_reference {
        config
    } else {
        config.replace("comment = ready.identifier", "comment = 'literal'")
    };
    scenario.write("main.crn", &config);
    scenario.run(&["init", "."]);
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, true);
    if !wait_reference {
        let config = fs::read_to_string(scenario.0.path().join("main.crn")).unwrap();
        scenario.write(
            "main.crn",
            &config.replace("comment = ready.identifier", "comment = 'literal'"),
        );
    }
    scenario
}

#[test]
fn wait_depends_on_removed_explicit_dependency_still_covered_by_wait() {
    let scenario = remove_explicit_dependency(true);
    let state = scenario.json("carina.state.json");
    let e = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "e")
        .unwrap();
    let v = e["dependency_bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dependency| dependency["identity"] == "v")
        .unwrap();
    assert_eq!(v["kind"], "OrderOnlyThroughWait", "{state:#}");
    assert_eq!(e["directives"]["depends_on"][0]["identity"], "v");
    assert!(e["directives"]["depends_on"][0].get("kind").is_none());

    scenario.run(&["plan", "."]);
    scenario.clear();
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.assert_order(Target::DestroyBeforeCreate, Reader::Update, false);
    scenario.clean();
}

#[test]
fn wait_depends_on_removed_explicit_dependency_without_wait_keeps_delete_block() {
    let scenario = remove_explicit_dependency(false);
    scenario.run(&["plan", "."]);
    scenario.clear();
    scenario.run(&["apply", "--auto-approve", "."]);
    let operations = scenario.operations();
    let all: Vec<_> = operations.lines().collect();
    let first = all
        .iter()
        .position(|line| !line.starts_with("read "))
        .unwrap();
    assert_eq!(
        &all[first..],
        [
            "update test.resource.e",
            "delete test.resource.v",
            "create test.resource.v"
        ],
        "main orders the consumer update before deleting its former dependency:\n{operations}"
    );
    scenario.clean();
}

fn data_source(target: Target) {
    for saved in [false, true] {
        for changed_read in [false, true] {
            let scenario = Scenario::applied(target, Reader::Read);
            let before_state = scenario.json("carina.state.json");
            let before_attributes = &before_state["resources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["identity"] == "c")
                .unwrap()["current"]["attributes"];
            scenario.configure(target, Reader::Read, true);
            if changed_read {
                let mut seed = scenario.json("mock.json");
                seed["data_sources"]["iam.Roles.q"]["names"] = json!(["b"]);
                scenario.write("mock.json", &seed.to_string());
            }
            let output = scenario.run(&["plan", "--json", "."]);
            let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
            let value = plan["data_source_values"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"]["identity"] == "q")
                .unwrap();
            assert_eq!(value["value"]["kind"], "deferred_to_apply", "{plan:#}");
            if saved {
                scenario.run(&["plan", "--out", "change.plan", "."]);
            }
            scenario.clear();
            scenario.run(&[
                "apply",
                "--auto-approve",
                if saved { "change.plan" } else { "." },
            ]);
            scenario.assert_order(target, Reader::Read, saved);
            if !changed_read {
                let after_state = scenario.json("carina.state.json");
                let after_attributes = &after_state["resources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["identity"] == "c")
                    .unwrap()["current"]["attributes"];
                assert!(before_attributes.is_object(), "{before_state:#}");
                assert_eq!(
                    after_attributes, before_attributes,
                    "same-value update must preserve c's attributes: {target:?}, saved={saved}"
                );
            }
            scenario.clean();
        }
    }
}

#[test]
fn wait_depends_on_upd_read() {
    data_source(Target::Update);
}
#[test]
fn wait_depends_on_cbd_read() {
    data_source(Target::CreateBeforeDestroy);
}
#[test]
fn wait_depends_on_dbc_read() {
    data_source(Target::DestroyBeforeCreate);
}

const PRIOR_VALUE_NOW_THROUGH_WAIT: &str =
    "mock.test.resource.e currently reads the value of mock.test.resource.v, and this change
  replaces mock.test.resource.v (destroy before create) while making mock.test.resource.e
  read `ready`, which waits on mock.test.resource.v. These cannot be ordered in one apply:
  mock.test.resource.e must be updated before the old mock.test.resource.v is deleted, but
  it can read `ready` only after the new mock.test.resource.v is created.
  Apply this in two steps:
    1. Apply the change to mock.test.resource.e first, without replacing mock.test.resource.v.
    2. Then apply the replacement of mock.test.resource.v.";

fn configure_prior_value_transition(
    scenario: &Scenario,
    key: &str,
    through_wait: bool,
    explicit: bool,
) {
    scenario.write(
        "main.crn",
        &format!(
            "let v = mock.test.resource {{ name = 'v' replacement_key = '{key}' }}
let r = mock.test.resource {{ name = 'r' comment = 'ready' }}
let ready = wait r {{ until = r.comment == 'ready' depends_on = [v] }}
let e = mock.test.resource {{ name = 'e' comment = {} {} }}
",
            if through_wait {
                "ready.identifier"
            } else {
                "v.name"
            },
            if explicit {
                "directives { depends_on = [v] }"
            } else {
                ""
            },
        ),
    );
}

fn applied_prior_value(explicit: bool) -> Scenario {
    let scenario = Scenario::new();
    configure_prior_value_transition(&scenario, "k1", false, explicit);
    scenario.run(&["init", "."]);
    scenario.run(&["apply", "--auto-approve", "."]);
    let state = scenario.json("carina.state.json");
    let e = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "e")
        .unwrap();
    assert_eq!(e["dependency_bindings"][0]["identity"], "v", "{state:#}");
    assert_eq!(e["dependency_bindings"][0]["kind"], "Value", "{state:#}");
    scenario
}

fn assert_prior_value_transition_rejected(explicit: bool) {
    // Measured on main 0f5b10578: update e -> delete v -> create v, then a clean plan.
    let scenario = applied_prior_value(explicit);
    let state = scenario.json("carina.state.json");
    configure_prior_value_transition(&scenario, "k2", true, false);
    scenario.clear();
    let outputs = [
        scenario.output(&["plan", "."]),
        scenario.output(&["apply", "--auto-approve", "."]),
    ];
    let after = scenario.json("carina.state.json");
    assert!(state["serial"].is_number(), "{state:#}");
    assert_eq!(after["serial"], state["serial"]);
    assert_eq!(after, state);
    for output in outputs {
        let rendered = text(&output);
        assert!(!output.status.success(), "{rendered}");
        assert_eq!(
            plan_errors(&output),
            [PRIOR_VALUE_NOW_THROUGH_WAIT],
            "{rendered}"
        );
        eprintln!("{rendered}");
        assert!(!rendered.contains("state refresh"), "{rendered}");
        assert!(!rendered.contains("name_prefix"), "{rendered}");
        assert!(!rendered.contains("refers to it"), "{rendered}");
    }
    // Plan and apply refresh managed rows before diagnosing the ordering conflict.
    assert!(
        scenario
            .operations()
            .lines()
            .all(|line| line.starts_with("read ")),
        "{}",
        scenario.operations(),
    );
}

#[test]
fn wait_depends_on_prior_value_now_through_wait_plan_error() {
    assert_prior_value_transition_rejected(false);
}

#[test]
fn wait_depends_on_prior_value_and_explicit_now_through_wait_plan_error() {
    assert_prior_value_transition_rejected(true);
}

#[test]
fn wait_depends_on_prior_value_multiple_waits_consumers_and_ordinary_dependent() {
    for ordinary in [false, true] {
        let scenario = Scenario::new();
        configure_prior_value_transition(&scenario, "k1", false, false);
        let initial = fs::read_to_string(scenario.0.path().join("main.crn")).unwrap();
        scenario.write(
            "main.crn",
            &initial.replace(
                "let e =",
                "let f = mock.test.resource { name = 'f' comment = v.name }\nlet e =",
            ),
        );
        scenario.run(&["init", "."]);
        scenario.run(&["apply", "--auto-approve", "."]);
        let before = scenario.json("carina.state.json");
        configure_prior_value_transition(&scenario, "k2", true, false);
        let desired = fs::read_to_string(scenario.0.path().join("main.crn")).unwrap();
        let desired = desired.replace("let ready =", "let b =").replace(
            "comment = ready.identifier",
            "comment = b.identifier tags = { other = a.identifier }",
        );
        scenario.write("main.crn", &format!(
            "{desired}\nlet a = wait r {{ until = r.comment == 'ready' depends_on = [v] }}\nlet f = mock.test.resource {{ name = 'f' comment = a.identifier tags = {{ other = b.identifier }} }}\n{}",
            if ordinary {
                "let direct = mock.test.resource { name = 'direct' comment = v.name }\nlet q = read mock.iam.Roles { name_regex = v.identifier }\nlet through_read = mock.test.resource { name = 'through-read' comment = q.names[0] }"
            } else { "" },
        ));
        scenario.clear();
        for args in [vec!["plan", "."], vec!["apply", "--auto-approve", "."]] {
            let output = scenario.output(&args);
            let rendered = text(&output);
            assert!(!output.status.success(), "{rendered}");
            let errors = plan_errors(&output);
            let expected = PRIOR_VALUE_NOW_THROUGH_WAIT
                .replace("`ready`", "`a` and `b`")
                .replace("which waits on", "which wait on");
            assert_eq!(errors.len(), 2 + usize::from(ordinary), "{rendered}");
            if ordinary {
                assert!(
                    errors[0].contains("because mock.test.resource.direct, mock.test.resource.through_read refer to it"),
                    "{rendered}"
                );
                assert!(errors[0].contains("name_prefix"), "{rendered}");
                assert!(!errors[0].contains("mock.test.resource.e"), "{rendered}");
                assert!(!errors[0].contains("mock.test.resource.f"), "{rendered}");
            }
            assert_eq!(
                &errors[usize::from(ordinary)..],
                [
                    expected.clone(),
                    expected.replace("mock.test.resource.e", "mock.test.resource.f")
                ]
            );
            assert_eq!(scenario.json("carina.state.json"), before);
            assert!(
                scenario
                    .operations()
                    .lines()
                    .all(|line| line.starts_with("read "))
            );
        }
    }
}

fn apply_prior_value_in_two_steps(changing_reader: bool) {
    for explicit in [false, true] {
        let scenario = applied_prior_value(explicit);
        configure_prior_value_transition(&scenario, "k1", true, false);
        scenario.clear();
        scenario.run(&["apply", "--auto-approve", "."]);
        assert!(scenario.operations().contains("update test.resource.e"));
        let state = scenario.json("carina.state.json");
        let e = state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == "e")
            .unwrap();
        let v = e["dependency_bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dependency| dependency["identity"] == "v")
            .unwrap();
        assert_eq!(v["kind"], "OrderOnlyThroughWait", "{state:#}");

        configure_prior_value_transition(&scenario, "k2", true, false);
        if changing_reader {
            // Give the reader a pending update to observe target -> wait -> reader.
            // With no reader effect, the unused wait is omitted from this apply.
            let config = fs::read_to_string(scenario.0.path().join("main.crn")).unwrap();
            scenario.write(
                "main.crn",
                &config.replace(
                    "comment = ready.identifier",
                    "comment = ready.identifier tags = { stage = 'second' }",
                ),
            );
        }
        scenario.clear();
        scenario.run(&["apply", "--auto-approve", "."]);
        scenario.assert_order(
            Target::DestroyBeforeCreate,
            if changing_reader {
                Reader::Update
            } else {
                Reader::Unchanged
            },
            false,
        );
        scenario.clean();
    }
}

#[test]
fn wait_depends_on_prior_value_two_applies_succeed() {
    apply_prior_value_in_two_steps(false);
}

#[test]
fn wait_depends_on_prior_value_two_applies_order_changing_reader() {
    apply_prior_value_in_two_steps(true);
}

#[test]
fn wait_depends_on_v22_requires_refresh_before_new_ordering() {
    let scenario = Scenario::applied(Target::DestroyBeforeCreate, Reader::Update);
    let mut state = scenario.json("carina.state.json");
    state["version"] = json!(22);
    for row in state["resources"].as_array_mut().unwrap() {
        if let Some(deps) = row
            .get_mut("dependency_bindings")
            .and_then(Value::as_array_mut)
        {
            for dependency in deps {
                dependency.as_object_mut().unwrap().remove("kind");
            }
        }
    }
    scenario.write("carina.state.json", &state.to_string());
    assert_unrecorded_state_requires_refresh(scenario);
}

#[test]
fn wait_depends_on_main_v23_without_kinds_requires_refresh_before_new_ordering() {
    let scenario = Scenario::new();
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, false);
    scenario.run(&["init", "."]);
    // Captured by applying this configuration with the mock provider using
    // main 8e374c8d7. Keep its address-only dependencies exactly as written.
    let fixture = include_str!("fixtures/wait_depends_on/main_8e374c8d7_v23.state.json");
    let state: Value = serde_json::from_str(fixture).unwrap();
    assert_eq!(state["version"], 23);
    let mut remote = scenario.json("mock.json");
    let mut dependency_count = 0;
    for row in state["resources"].as_array().unwrap() {
        let current = &row["current"];
        assert_eq!(current["kind"], "applied");
        remote["states"][current["identifier"].as_str().unwrap()] = current["attributes"].clone();
        for dependency in row["dependency_bindings"].as_array().unwrap() {
            assert!(dependency.get("kind").is_none());
            dependency_count += 1;
        }
    }
    assert_eq!(dependency_count, 2);
    scenario.write("mock.json", &remote.to_string());
    scenario.write("carina.state.json", fixture);
    let output = scenario.run(&["apply", "--auto-approve", "."]);
    assert!(
        text(&output).contains("No changes needed."),
        "{}",
        text(&output)
    );
    assert_eq!(
        fs::read_to_string(scenario.0.path().join("carina.state.json")).unwrap(),
        fixture,
        "a no-op apply must not rewrite an earlier v23 document"
    );
    assert_unrecorded_state_requires_refresh(scenario);
}

fn assert_unrecorded_state_requires_refresh(scenario: Scenario) {
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, true);
    let project_dir = scenario.0.path().to_str().unwrap();
    let output = scenario.output(&["plan", project_dir]);
    assert!(
        !output.status.success(),
        "unrecorded dependencies must keep the conservative prior-consumer edge: {}",
        text(&output)
    );
    assert_refresh_hint(&output, &format!("carina state refresh {project_dir}"));

    // Refresh identical remote values: metadata must be rewritten even without drift.
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, false);
    scenario.run(&["state", "refresh", "."]);
    let state = scenario.json("carina.state.json");
    assert_eq!(state["version"], 23);
    let e = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "e")
        .unwrap();
    let v = e["dependency_bindings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dep| dep["identity"] == "v")
        .unwrap();
    assert_eq!(v["kind"], "OrderOnlyThroughWait", "{state:#}");
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, true);
    scenario.run(&["plan", "."]);
    scenario.clear();
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.assert_order(Target::DestroyBeforeCreate, Reader::Update, false);
    scenario.clean();
}

fn apply_reader_update_before_replacement(saved: bool) {
    let scenario = Scenario::applied(Target::DestroyBeforeCreate, Reader::Update);
    // Keep v at k1, but give e a real effect so saved apply rewrites its row.
    let config = fs::read_to_string(scenario.0.path().join("main.crn")).unwrap();
    scenario.write(
        "main.crn",
        &config.replace(
            "comment = ready.identifier",
            "comment = ready.identifier tags = { a = 'b' }",
        ),
    );
    if saved {
        scenario.run(&["plan", "--out", "reader.plan", "."]);
        let plan = scenario.json("reader.plan");
        assert!(
            !plan.to_string().contains("OrderOnlyThroughWait"),
            "{plan:#}"
        );
    }
    scenario.clear();
    scenario.run(&[
        "apply",
        "--auto-approve",
        if saved { "reader.plan" } else { "." },
    ]);
    assert!(scenario.operations().contains("update test.resource.e"));
    let state = scenario.json("carina.state.json");
    let e = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "e")
        .unwrap();
    for dependency in e["dependency_bindings"].as_array().unwrap() {
        let expected = if saved {
            "NotRecorded"
        } else if dependency["identity"] == "v" {
            "OrderOnlyThroughWait"
        } else {
            "Value"
        };
        assert_eq!(dependency["kind"], expected, "saved={saved}: {state:#}");
    }
    assert!(
        e["dependency_bindings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|dependency| dependency["identity"] == "v")
    );

    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, true);
    let config = fs::read_to_string(scenario.0.path().join("main.crn")).unwrap();
    scenario.write("main.crn", &config.replace("a = 'b'", "a = 'c'"));
    if saved {
        let output = scenario.output(&["plan", "."]);
        assert!(!output.status.success(), "{}", text(&output));
        assert_refresh_hint(&output, "carina state refresh");
        scenario.run(&["state", "refresh", "."]);
        let state = scenario.json("carina.state.json");
        let e = state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == "e")
            .unwrap();
        let v = e["dependency_bindings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dependency| dependency["identity"] == "v")
            .unwrap();
        assert_eq!(v["kind"], "OrderOnlyThroughWait", "{state:#}");
    }
    scenario.run(&["plan", "."]);
    scenario.clear();
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.assert_order(Target::DestroyBeforeCreate, Reader::Update, false);
    scenario.clean();
}

#[test]
fn wait_depends_on_saved_apply_requires_refresh_before_new_ordering() {
    apply_reader_update_before_replacement(true);
}

#[test]
fn wait_depends_on_live_apply_records_kinds_before_new_ordering() {
    apply_reader_update_before_replacement(false);
}
