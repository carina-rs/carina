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

#[test]
fn wait_depends_on_prior_value_unique_name_error_has_no_refresh_hint() {
    let scenario = Scenario::applied(Target::DestroyBeforeCreate, Reader::Update);
    let mut state = scenario.json("carina.state.json");
    let consumer = state["resources"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["identity"] == "e")
        .unwrap();
    let dependency = consumer["dependency_bindings"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|dependency| dependency["identity"] == "v")
        .unwrap();
    dependency["kind"] = json!("Value");
    scenario.write("carina.state.json", &state.to_string());
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, true);

    let output = scenario.output(&["plan", "."]);
    let rendered = text(&output);
    assert!(!output.status.success(), "{rendered}");
    assert!(
        rendered.contains("because mock.test.resource.e refers to it"),
        "{rendered}"
    );
    assert!(!rendered.contains("state refresh"), "{rendered}");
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
    scenario.configure(Target::DestroyBeforeCreate, Reader::Update, true);
    let project_dir = scenario.0.path().to_str().unwrap();
    let output = scenario.output(&["plan", project_dir]);
    assert!(
        !output.status.success(),
        "v22 must keep the conservative prior-consumer edge: {}",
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
