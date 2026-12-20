//! Finished-plan read deferral (#4807, #4662) and shared cycle validation.

use std::fs;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario(TempDir);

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
                "data_sources": {
                    "iam.Roles.lookup": { "names_from_name_regex": true },
                    "iam.Roles.q": { "names_from_name_regex": true },
                    "iam.Roles.q2": { "names_from_name_regex": true }
                }
            })
            .to_string(),
        );
        scenario.run(&["init", "."]);
        scenario
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.path().join(name), text).unwrap();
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

    fn operations(&self) -> String {
        fs::read_to_string(self.0.path().join("operations.log")).unwrap_or_default()
    }

    fn clear(&self) {
        self.write("operations.log", "");
    }

    fn require_existing_read_input(&self) {
        let mut seed: Value =
            serde_json::from_slice(&fs::read(self.0.path().join("mock.json")).unwrap()).unwrap();
        seed["data_sources"]["iam.Roles.q"]["require_existing_match"] = json!(true);
        self.write("mock.json", &seed.to_string());
    }

    fn clean(&self) {
        let output = self.run(&["plan", "."]);
        assert!(text(&output).contains("No changes."), "{}", text(&output));
    }

    fn attributes(&self, binding: &str) -> Value {
        let state: Value =
            serde_json::from_slice(&fs::read(self.0.path().join("carina.state.json")).unwrap())
                .unwrap();
        state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == binding)
            .unwrap()["current"]["attributes"]
            .clone()
    }

    fn apply(&self, saved: bool) -> Output {
        if saved {
            self.run(&["apply", "--auto-approve", "change.plan"])
        } else {
            self.run(&["apply", "--auto-approve", "."])
        }
    }

    fn timing(&self, binding: &str, deferred: bool) -> Value {
        let output = self.run(&["plan", "--json", "."]);
        let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
        let value = plan["data_source_values"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"]["identity"] == binding)
            .unwrap();
        assert_eq!(
            value["value"]["kind"],
            if deferred {
                "deferred_to_apply"
            } else {
                "read"
            },
            "read timing for {binding}: {value:#}"
        );
        plan
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn ordered(operations: &str, expected: &[&str]) {
    let lines: Vec<_> = operations.lines().collect();
    let mut start = 0;
    for operation in expected {
        let offset = lines[start..]
            .iter()
            .position(|line| line.contains(operation))
            .unwrap_or_else(|| panic!("missing {operation} after {start}:\n{operations}"));
        start += offset + 1;
    }
}

fn wait_config(tag: &str, key: &str, replace_consumer: bool) -> String {
    format!(
        r#"
let cert = mock.test.resource {{ name_prefix = "cert-" comment = "ready" tags = {{ k = "{tag}" }} replacement_key = "{key}" }}
let ready = wait cert {{ until = cert.comment == "ready" }}
let lookup = read mock.iam.Roles {{ name_regex = ready.identifier }}
let z = mock.test.resource {{ name = "z" comment = lookup.names[0] {} }}
"#,
        if replace_consumer {
            "replacement_key = lookup.names[0]"
        } else {
            ""
        }
    )
}

fn wait_change(saved: bool, replace_target: bool, replace_consumer: bool) {
    let scenario = Scenario::new();
    scenario.write("main.crn", &wait_config("a", "k1", replace_consumer));
    scenario.timing("lookup", true);
    scenario.clear();
    let initial = scenario.run(&["apply", "--auto-approve", "."]);
    ordered(
        &text(&initial),
        &[
            "  ✓ Create mock.test.resource cert",
            "  ✓ Wait ready",
            "  ✓ Read mock.iam.Roles lookup",
            "  ✓ Create mock.test.resource z",
        ],
    );
    ordered(
        &scenario.operations(),
        &[
            "create test.resource.cert",
            "read test.resource.cert",
            "read iam.Roles.lookup",
            "create test.resource.z",
        ],
    );
    scenario.clean();
    scenario.timing("lookup", false);
    scenario.write(
        "main.crn",
        &wait_config(
            if replace_target { "a" } else { "b" },
            if replace_target { "k2" } else { "k1" },
            replace_consumer,
        ),
    );
    let plan = scenario.timing("lookup", true);
    assert!(
        plan["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect.get("Wait").is_some()),
        "{plan:#}"
    );
    let output = scenario.run(&["plan", "--out", "change.plan", "."]);
    let rendered = text(&output);
    assert!(
        rendered.contains("> ready")
            && (rendered.contains("known after apply") || rendered.contains("→ lookup.names[0]")),
        "{rendered}"
    );
    if replace_consumer {
        assert!(rendered.contains("-/+ mock.test.resource z"), "{rendered}");
    }
    scenario.clear();
    let apply = scenario.apply(saved);
    let operations = scenario.operations();
    ordered(
        &operations,
        &[
            if replace_target {
                "create test.resource.cert"
            } else {
                "update test.resource.cert"
            },
            "read test.resource.cert",
            "read iam.Roles.lookup",
            if replace_consumer {
                "delete test.resource.z"
            } else {
                "update test.resource.z"
            },
        ],
    );
    ordered(
        &text(&apply),
        &["  ✓ Wait ready", "  ✓ Read mock.iam.Roles lookup"],
    );
    if replace_consumer {
        ordered(
            &operations,
            &["delete test.resource.z", "create test.resource.z"],
        );
    }
    if replace_target {
        ordered(
            &operations,
            &[
                "read iam.Roles.lookup",
                if replace_consumer {
                    "delete test.resource.z"
                } else {
                    "update test.resource.z"
                },
                "delete test.resource.cert",
            ],
        );
    }
    assert_eq!(
        scenario.attributes("z")["comment"],
        scenario.attributes("cert")["identifier"]
    );
    scenario.clean();
}

#[test]
fn w1_w2_w3_wait_update_live() {
    wait_change(false, false, false);
}
#[test]
fn w3s_wait_update_saved_plan() {
    wait_change(true, false, false);
}
#[test]
fn w4_wait_replacement() {
    wait_change(false, true, false);
}
#[test]
fn w6_wait_replacement_replaces_consumer() {
    wait_change(false, true, true);
}
#[test]
fn w7_wait_update_replaces_consumer() {
    wait_change(false, false, true);
}

#[test]
fn w5_move_only_keeps_wait_read_at_plan_time() {
    let scenario = Scenario::new();
    let initial = wait_config("a", "k1", false).replace("name_prefix = \"cert-\"", "name = \"c\"");
    scenario.write("main.crn", &initial);
    scenario.run(&["apply", "--auto-approve", "."]);
    let before = scenario.attributes("z");
    scenario.write(
        "main.crn",
        &format!(
            "moved {{ from = mock.test.resource 'cert' to = mock.test.resource 'cert2' }}\n{}",
            initial.replace("cert", "cert2")
        ),
    );
    let plan = scenario.timing("lookup", false);
    let effects = plan["plan"]["effects"].as_array().unwrap();
    assert!(
        effects.iter().any(|effect| effect.get("Move").is_some()),
        "{plan:#}"
    );
    assert!(
        effects
            .iter()
            .all(|effect| effect.get("Move").is_some() || effect.get("Read").is_some()),
        "{plan:#}"
    );
    scenario.clear();
    let output = scenario.run(&["apply", "--auto-approve", "."]);
    assert!(!text(&output).contains("✓ Wait"), "{}", text(&output));
    assert!(
        scenario
            .operations()
            .lines()
            .all(|line| line.starts_with("read ")),
        "{}",
        scenario.operations()
    );
    assert_eq!(scenario.attributes("z"), before);
    scenario.clean();
}

#[test]
fn unsatisfied_wait_without_a_target_change_defers_its_only_read() {
    let scenario = Scenario::new();
    let initial = r#"
let cert = mock.test.resource { name = "c" comment = "ready" }
let ready = wait cert { until = cert.comment == "ready" timeout = 1s }
let lookup = read mock.iam.Roles { name_regex = ready.identifier }
"#;
    scenario.write("main.crn", initial);
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.write(
        "main.crn",
        &initial.replace("== \"ready\"", "== \"notyet\""),
    );
    let plan = scenario.timing("lookup", true);
    let effects = plan["plan"]["effects"].as_array().unwrap();
    assert!(
        effects.iter().any(|effect| effect.get("Wait").is_some()),
        "{plan:#}"
    );
    assert!(
        effects
            .iter()
            .all(|effect| effect.get("Read").is_some() || effect.get("Wait").is_some()),
        "{plan:#}"
    );
}

fn update_config(
    comment: &str,
    tag: &str,
    input: &str,
    alias: bool,
    consumer: bool,
    chain: bool,
) -> String {
    format!(
        r#"
let r = mock.test.resource {{ name = "a" comment = "{comment}" tags = {{ t = "{tag}" }} }}
{}
let q = read mock.iam.Roles {{ name_regex = {input} }}
{}
{}
"#,
        if alias { "let rc = r.comment" } else { "" },
        if chain {
            "let q2 = read mock.iam.Roles { name_regex = q.names[0] }"
        } else {
            ""
        },
        if consumer {
            "let c = mock.test.resource { name = 'c' comment = q.names[0] }"
        } else {
            ""
        }
    )
}

#[allow(clippy::too_many_arguments)]
fn update_case(
    input: &str,
    alias: bool,
    tags_only: bool,
    consumer: bool,
    chain: bool,
    deferred: bool,
    saved: bool,
    expected: &str,
) {
    let scenario = Scenario::new();
    scenario.write(
        "main.crn",
        &update_config("1", "1", input, alias, consumer, chain),
    );
    scenario.run(&["apply", "--auto-approve", "."]);
    if input == "r.comment" || input == "rc" {
        scenario.require_existing_read_input();
    }
    scenario.write(
        "main.crn",
        &update_config(
            if tags_only { "1" } else { "2" },
            if tags_only { "2" } else { "1" },
            input,
            alias,
            consumer,
            chain,
        ),
    );
    scenario.timing("q", deferred);
    if chain {
        scenario.timing("q2", deferred);
    }
    let plan = scenario.run(&["plan", "--out", "change.plan", "."]);
    let rendered = text(&plan);
    if deferred {
        assert!(
            !rendered.contains("Data sources read during plan:"),
            "{rendered}"
        );
    } else {
        assert!(
            rendered.contains("Data sources read during plan:"),
            "{rendered}"
        );
    }
    if consumer {
        assert!(rendered.contains("~ mock.test.resource c"), "{rendered}");
    }
    scenario.clear();
    scenario.apply(saved);
    let operations = scenario.operations();
    if deferred {
        ordered(&operations, &["update test.resource.r", "read iam.Roles.q"]);
    } else if !saved {
        assert_eq!(
            operations
                .lines()
                .filter(|line| *line == "read iam.Roles.q")
                .count(),
            1,
            "a plan-time read must run exactly once:\n{operations}"
        );
        let read = operations
            .lines()
            .position(|line| line == "read iam.Roles.q")
            .unwrap();
        let update = operations
            .lines()
            .position(|line| line == "update test.resource.r")
            .unwrap();
        assert!(
            read < update,
            "a plan-time read must precede the update:\n{operations}"
        );
    }
    if chain {
        ordered(&operations, &["read iam.Roles.q", "read iam.Roles.q2"]);
    }
    if consumer {
        ordered(
            &operations,
            &[
                "update test.resource.r",
                "read iam.Roles.q",
                "update test.resource.c",
            ],
        );
        assert_eq!(scenario.attributes("c")["comment"], expected);
    }
    let next = scenario.timing("q", false);
    let observed = next["data_source_values"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"]["identity"] == "q")
        .unwrap();
    assert_eq!(
        observed["value"]["value"]["attributes"]["names"],
        json!({"List": [{"String": expected}]}),
        "{observed:#}"
    );
    scenario.clean();
}

#[test]
fn u1_changed_input_live_and_saved() {
    for saved in [false, true] {
        update_case("r.comment", false, false, false, false, true, saved, "2");
    }
}
#[test]
fn update_input_absent_from_current_state_defers_live_and_saved() {
    for saved in [false, true] {
        let scenario = Scenario::new();
        scenario.write("main.crn", "let r = mock.test.resource { name = 'a' }\n");
        scenario.run(&["apply", "--auto-approve", "."]);
        assert!(scenario.attributes("r").get("comment").is_none());
        scenario.require_existing_read_input();
        scenario.write(
            "main.crn",
            "let r = mock.test.resource { name = 'a' comment = '2' }\nlet q = read mock.iam.Roles { name_regex = r.comment }\nlet c = mock.test.resource { name = 'c' comment = q.names[0] }\n",
        );
        scenario.timing("q", true);
        scenario.run(&["plan", "--out", "change.plan", "."]);
        scenario.clear();
        scenario.apply(saved);
        ordered(
            &scenario.operations(),
            &[
                "update test.resource.r",
                "read iam.Roles.q",
                "create test.resource.c",
            ],
        );
        assert_eq!(scenario.attributes("c")["comment"], "2");
        scenario.clean();
    }
}

#[test]
fn current_state_input_evaluation_failure_defers_live_and_saved() {
    for saved in [false, true] {
        let scenario = Scenario::new();
        scenario.write(
            "main.crn",
            "let r = mock.test.resource { name = 'a' comment = 'not-a-cidr' }\n",
        );
        scenario.run(&["apply", "--auto-approve", "."]);
        assert_eq!(scenario.attributes("r")["comment"], "not-a-cidr");
        scenario.write(
            "main.crn",
            r#"
let r = mock.test.resource { name = 'a' comment = '10.0.0.0/16' }
let q = read mock.iam.Roles { name_regex = cidr_subnet(r.comment, 8, 1) }
let c = mock.test.resource { name = 'c' comment = q.names[0] }
"#,
        );
        let output = scenario.run(&["plan", "--out", "change.plan", "."]);
        let rendered = text(&output);
        assert!(rendered.contains("~ mock.test.resource r"), "{rendered}");
        assert!(rendered.contains("<= mock.iam.Roles q"), "{rendered}");
        assert!(
            !rendered.contains("Data sources read during plan:"),
            "{rendered}"
        );
        let plan = scenario.timing("q", true);
        let read = plan["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|effect| effect.get("Read"))
            .unwrap();
        assert_eq!(
            read["resource"]["attributes"]["name_regex"],
            json!({"String": "10.0.1.0/24"}),
            "{plan:#}"
        );
        scenario.clear();
        let apply = scenario.apply(saved);
        ordered(
            &text(&apply),
            &[
                "  ✓ Update mock.test.resource r",
                "  ✓ Read mock.iam.Roles q",
                "  ✓ Create mock.test.resource c",
            ],
        );
        ordered(
            &scenario.operations(),
            &[
                "update test.resource.r",
                "read iam.Roles.q",
                "create test.resource.c",
            ],
        );
        assert_eq!(scenario.attributes("r")["comment"], "10.0.0.0/16");
        assert_eq!(scenario.attributes("c")["comment"], "10.0.1.0/24");
        scenario.clean();
    }
}

#[test]
fn invalid_plan_time_input_still_fails_plan_and_apply() {
    let scenario = Scenario::new();
    scenario.write(
        "main.crn",
        "let r = mock.test.resource { name = 'a' comment = '10.0.0.0/16' }\n",
    );
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.write(
        "main.crn",
        r#"
let r = mock.test.resource { name = 'a' comment = 'not-a-cidr' }
let q = read mock.iam.Roles { name_regex = cidr_subnet(r.comment, 8, 1) }
"#,
    );
    scenario.clear();
    for args in [vec!["plan", "."], vec!["apply", "--auto-approve", "."]] {
        let output = scenario.output(&args);
        let rendered = text(&output);
        assert!(!output.status.success(), "{args:?}:\n{rendered}");
        assert!(
            rendered.contains(
                "cidr_subnet() invalid CIDR format: 'not-a-cidr' (expected 'address/prefix')"
            ),
            "{args:?}:\n{rendered}"
        );
    }
    assert!(
        scenario
            .operations()
            .lines()
            .all(|line| line.starts_with("read ")),
        "{}",
        scenario.operations()
    );
    assert_eq!(scenario.attributes("r")["comment"], "10.0.0.0/16");
}

#[test]
fn u2_equal_input_on_other_update_stays_plan_time() {
    update_case("r.comment", false, true, false, false, false, false, "1");
}
#[test]
fn u3_changed_input_through_let() {
    update_case("rc", true, false, false, false, true, false, "2");
}
#[test]
fn u3_changed_input_through_sibling_let() {
    let scenario = Scenario::new();
    scenario.write("alias.crn", "let rc = r.comment\n");
    scenario.write(
        "main.crn",
        &update_config("1", "1", "rc", false, false, false),
    );
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.require_existing_read_input();
    scenario.write(
        "main.crn",
        &update_config("2", "1", "rc", false, false, false),
    );
    scenario.timing("q", true);
    scenario.clear();
    scenario.run(&["apply", "--auto-approve", "."]);
    ordered(
        &scenario.operations(),
        &["update test.resource.r", "read iam.Roles.q"],
    );
    scenario.clean();
}
#[test]
fn u4_equal_interpolated_builtin_result_stays_plan_time() {
    update_case(
        r#""len-${length(r.comment)}""#,
        false,
        false,
        false,
        false,
        false,
        false,
        "len-1",
    );
}
#[test]
fn u5_changed_input_updates_consumer() {
    update_case("r.comment", false, false, true, false, true, false, "2");
}
#[test]
fn changed_input_deferral_is_inherited_by_downstream_reads() {
    update_case("r.comment", false, false, false, true, true, false, "2");
}

#[test]
fn cyclic_wait_read_fails_validate_and_plan_before_mutations() {
    let scenario = Scenario::new();
    scenario.write(
        "main.crn",
        r#"
let cert = mock.test.resource { name = "c" comment = lookup.names[0] }
let ready = wait cert { until = cert.name == "c" }
let lookup = read mock.iam.Roles { name_regex = ready.identifier }
"#,
    );
    scenario.clear();
    let mut failures = Vec::new();
    for args in [
        vec!["validate", "."],
        vec!["plan", "."],
        vec!["plan", "--out", "cycle.plan", "."],
    ] {
        let output = scenario.output(&args);
        let message = text(&output);
        if output.status.success()
            || !message.contains("Circular dependency detected:")
            || !message.contains("cert")
            || !message.contains("ready")
            || !message.contains("lookup")
        {
            failures.push(format!(
                "{args:?} must reject the named circular dependency:\n{message}"
            ));
        }
        assert!(
            scenario
                .operations()
                .lines()
                .all(|line| line.starts_with("read ")),
            "{}",
            scenario.operations()
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(!scenario.0.path().join("cycle.plan").exists());
}

fn module_query_scenario(module: &str) -> Scenario {
    let scenario = Scenario::new();
    fs::create_dir(scenario.0.path().join("mod")).unwrap();
    scenario.write("mod/main.crn", module);
    let mut seed: Value =
        serde_json::from_slice(&fs::read(scenario.0.path().join("mock.json")).unwrap()).unwrap();
    seed["data_sources"]["iam.Roles.m.q"] = json!({"names_from_name_regex": true});
    scenario.write("mock.json", &seed.to_string());
    scenario
}

#[test]
fn scope_module_local_managed_input_defers() {
    let scenario = module_query_scenario(
        r#"
arguments { value: String }
let r = mock.test.resource { name = "a" comment = value }
let q = read mock.iam.Roles { name_regex = r.comment }
"#,
    );
    scenario.write(
        "main.crn",
        "let module = use { source = './mod' }\nlet m = module { value = '1' }\n",
    );
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.write(
        "main.crn",
        "let module = use { source = './mod' }\nlet m = module { value = '2' }\n",
    );
    scenario.timing("m.q", true);
    scenario.clear();
    scenario.run(&["apply", "--auto-approve", "."]);
    ordered(
        &scenario.operations(),
        &["update test.resource.m.r", "read iam.Roles.m.q"],
    );
    scenario.clean();
}

fn module_argument_configuration(comment: &str, input: &str) -> String {
    format!(
        "let r = mock.test.resource {{ name = 'a' comment = '{comment}' }}\nlet module = use {{ source = './mod' }}\nlet m = module {{ value = {input} }}\n"
    )
}

#[test]
fn scope_module_forwarded_if_read_defers_live_and_saved() {
    for saved in [false, true] {
        let scenario = module_query_scenario(
            "arguments { flag: Bool value: String }\nlet inner = use { source = '../inner' }\nlet forwarded = inner { flag = flag value = value }\n",
        );
        fs::create_dir(scenario.0.path().join("inner")).unwrap();
        scenario.write(
            "inner/main.crn",
            "arguments { flag: Bool value: String }\nlet q = if flag { read mock.iam.Roles { name_regex = value } }\n",
        );
        let mut seed: Value =
            serde_json::from_slice(&fs::read(scenario.0.path().join("mock.json")).unwrap())
                .unwrap();
        seed["data_sources"]["iam.Roles.m.forwarded.q"] = json!({"names_from_name_regex": true});
        scenario.write("mock.json", &seed.to_string());
        let configuration = |comment: &str| {
            format!(
                "let r = mock.test.resource {{ name = 'a' comment = '{comment}' }}\nlet module = use {{ source = './mod' }}\nlet m = module {{ flag = true value = r.comment }}\n"
            )
        };
        scenario.write("main.crn", &configuration("1"));
        scenario.run(&["apply", "--auto-approve", "."]);
        scenario.write("main.crn", &configuration("2"));
        scenario.timing("m.forwarded.q", true);
        scenario.run(&["plan", "--out", "change.plan", "."]);
        scenario.clear();
        scenario.apply(saved);
        ordered(
            &scenario.operations(),
            &["update test.resource.r", "read iam.Roles.m.forwarded.q"],
        );
        scenario.clean();
    }
}

#[test]
fn scope_module_unfolded_argument_keeps_equal_input_at_plan_time() {
    let scenario = module_query_scenario(
        "arguments { value: String }\nlet q = read mock.iam.Roles { name_regex = value }\n",
    );
    scenario.write(
        "main.crn",
        &module_argument_configuration("1", "r.identifier"),
    );
    scenario.run(&["apply", "--auto-approve", "."]);
    scenario.write(
        "main.crn",
        &module_argument_configuration("2", "r.identifier"),
    );
    scenario.timing("m.q", false);
    scenario.clear();
    scenario.run(&["apply", "--auto-approve", "."]);
    ordered(
        &scenario.operations(),
        &["read iam.Roles.m.q", "update test.resource.r"],
    );
    scenario.clean();
}

#[test]
fn scope_module_value_argument_defers_live_and_saved() {
    for saved in [false, true] {
        let scenario = module_query_scenario(
            "arguments { value: String }\nlet q = read mock.iam.Roles { name_regex = value }\n",
        );
        scenario.write("main.crn", &module_argument_configuration("1", "r.comment"));
        scenario.run(&["apply", "--auto-approve", "."]);
        scenario.write("main.crn", &module_argument_configuration("2", "r.comment"));
        scenario.timing("m.q", true);
        scenario.run(&["plan", "--out", "change.plan", "."]);
        scenario.clear();
        scenario.apply(saved);
        ordered(
            &scenario.operations(),
            &["update test.resource.r", "read iam.Roles.m.q"],
        );
        scenario.clean();
    }
}

fn function_input_case(input: &str, expected: &str, deferred: bool) {
    for saved in [false, true] {
        let scenario = Scenario::new();
        scenario.write(
            "functions.crn",
            r#"
fn pick(value: String): String { value }
fn sized(value: String): String { "len-${length(value)}" }
"#,
        );
        scenario.write(
            "main.crn",
            &update_config("1", "1", input, false, false, false),
        );
        scenario.run(&["apply", "--auto-approve", "."]);
        if deferred {
            scenario.require_existing_read_input();
        }
        scenario.write(
            "main.crn",
            &update_config("2", "1", input, false, false, false),
        );
        scenario.timing("q", deferred);
        scenario.run(&["plan", "--out", "change.plan", "."]);
        scenario.clear();
        scenario.apply(saved);
        if deferred {
            ordered(
                &scenario.operations(),
                &["update test.resource.r", "read iam.Roles.q"],
            );
        }
        let next = scenario.timing("q", false);
        let observed = next["data_source_values"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"]["identity"] == "q")
            .unwrap();
        assert_eq!(
            observed["value"]["value"]["attributes"]["names"],
            json!({"List": [{"String": expected}]})
        );
        scenario.clean();
    }
}

#[test]
fn scope_user_function_changed_result_defers() {
    function_input_case("pick(r.comment)", "2", true);
}

#[test]
fn scope_user_function_equal_result_stays_plan_time() {
    function_input_case("sized(r.comment)", "len-1", false);
}
