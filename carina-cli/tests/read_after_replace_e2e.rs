//! Regressions for reads after managed changes (carina#4656, carina#4662, carina#4663).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    input: &'static str,
    old_input: &'static str,
    changed_attribute: &'static str,
}

impl Case {
    fn new(name: &'static str) -> Self {
        let (input, old_input, changed_attribute) = match name {
            "replace_user_attribute" | "update_other_attribute_control" => {
                ("r.replacement_key", "k1", "comment")
            }
            "update_input_attribute"
            | "update_via_let"
            | "update_via_module_argument"
            | "update_chained"
            | "no_change_control" => ("r.comment", "1", "comment"),
            "update_in_interpolation" => ("'^${r.comment}$'", "^1$", "comment"),
            "update_nested_field" => (
                "r.lifecycle_configuration.transition.storage_class",
                "1",
                "lifecycle_configuration",
            ),
            "replace_with_new_upstream_read_uses_create_before_destroy" => {
                (r#""${r.comment}-${n.identifier}""#, "1", "replacement_key")
            }
            "moved_upstream_is_not_a_replacement" => ("r2.identifier", "a-id", "comment"),
            "replace_plain"
            | "replace_via_let"
            | "replace_in_module"
            | "replace_cascade"
            | "replace_chained"
            | "replace_read_without_create_only_consumer"
            | "inplace_control" => ("r.identifier", "a-id", "comment"),
            _ => panic!("unknown read-after-change case {name}"),
        };
        Self {
            name,
            input,
            old_input,
            changed_attribute,
        }
    }

    fn replacement(self) -> bool {
        self.name.starts_with("replace_")
    }
    fn has_consumer(self) -> bool {
        self.name != "replace_read_without_create_only_consumer"
    }
    fn create_before_destroy(self) -> bool {
        self.replacement() && self.has_consumer()
    }
    fn control(self) -> bool {
        self.name.ends_with("control")
    }
    fn updates_read_input(self) -> bool {
        self.name.starts_with("update_") && !self.control()
    }
    fn chained(self) -> bool {
        self.name.ends_with("chained")
    }
    fn module(self) -> bool {
        matches!(
            self.name,
            "replace_in_module" | "update_via_module_argument"
        )
    }
    fn has_new_upstream(self) -> bool {
        self.name == "replace_with_new_upstream_read_uses_create_before_destroy"
    }

    fn expected_read_input(self, identity: &str) -> Value {
        if self.control() {
            return json!({"String": self.old_input});
        }
        if identity == "q2" {
            return json!({"ResourceRef": {"path": {
                "binding": "q", "attribute": "names",
                "segments": [{"kind": "subscript", "index_kind": "int", "index": 0}]
            }}});
        }
        if self.name == "replace_user_attribute" {
            return json!({"String": "k2"});
        }
        if self.has_new_upstream() {
            return json!({"Interpolation": [
                {"Literal": "1-"},
                {"Expr": {"ResourceRef": {"path": {"binding": "n", "attribute": "identifier"}}}}
            ]});
        }
        json!({"ResourceRef": {"path": {"binding": "r", "attribute": "identifier"}}})
    }
}

struct Scenario {
    case: Case,
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
    operation_log: PathBuf,
    suffix: bool,
    fresh_reads: BTreeMap<String, Value>,
}

impl Scenario {
    fn applied_fixture(name: &'static str) -> Self {
        Self::applied_fixture_with_consumer(name, None)
    }

    fn applied_fixture_with_consumer(name: &'static str, prevent_destroy: Option<bool>) -> Self {
        Self::applied_fixture_with_config(name, prevent_destroy, false)
    }

    fn applied_fixture_with_config(
        name: &'static str,
        prevent_destroy: Option<bool>,
        loop_consumer: bool,
    ) -> Self {
        let case = Case::new(name);
        let temp = tempfile::tempdir().expect("create temporary project");
        let project = temp.path().to_path_buf();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/read_after_replace")
            .join(case.name);
        copy_fixture(&fixture, &project);
        let mut scenario = Self {
            case,
            mock_state: project.join("mock-provider-state.json"),
            operation_log: project.join("mock-operations.log"),
            project,
            _temp: temp,
            suffix: false,
            fresh_reads: BTreeMap::new(),
        };
        if let Some(prevent_destroy) = prevent_destroy {
            let mut seed = read_json_file(&scenario.mock_state);
            seed["data_sources"]["iam.Roles.q"]["names_by_name_regex"]["b-v2-id"] = json!(["old"]);
            fs::write(
                &scenario.mock_state,
                serde_json::to_vec_pretty(&seed).unwrap(),
            )
            .unwrap();
            fs::write(
                scenario.project.join("data.crn"),
                format!(
                    r#"
let q = read mock.iam.Roles {{
  name_regex = r.identifier
}}
let c = mock.test.resource {{
  name = "c-${{q.names[0]}}"
  {}
}}
"#,
                    if prevent_destroy {
                        "directives { prevent_destroy = true }"
                    } else {
                        ""
                    }
                ),
            )
            .unwrap();
        }
        if loop_consumer {
            fs::write(
                scenario.project.join("data.crn"),
                format!(
                    r#"
let q = read mock.iam.Roles {{ name_regex = {} }}
let consumers = for (_, item) in q.names {{
  mock.test.resource {{ name = "c-${{item}}" }}
}}
"#,
                    case.input
                ),
            )
            .unwrap();
        }
        assert_success("carina init", &scenario.carina(&["init", "."]));

        // Measure read addresses before any resource exists, including generated
        // module addresses. Do not prescribe how user-written inputs are encoded.
        let fresh = scenario.carina(&["plan", "--json", "."]);
        assert_success("fresh-create JSON plan", &fresh);
        scenario.fresh_reads = read_effects(&parse_json(&fresh));
        assert_eq!(
            scenario.fresh_reads.len(),
            if case.chained() { 2 } else { 1 },
            "fresh-create plan must retain every deferred read"
        );
        if case.name == "replace_plain" {
            assert_eq!(
                scenario.fresh_reads["q"]["resource"]["attributes"]["name_regex"],
                json!({"ResourceRef": {"path": {"binding": "r", "attribute": "identifier"}}}),
                "fresh-create read input must retain r.identifier"
            );
        }
        if case.module() {
            // Anonymous module calls have generated instance names (m_<hash>.q).
            // Use the measured address rather than depending on that hash.
            let identity = scenario.fresh_reads.keys().next().expect("module read");
            assert!(
                identity.starts_with("m_") && identity.ends_with(".q"),
                "{identity}"
            );
            let mut seed = read_json_file(&scenario.mock_state);
            let sources = seed["data_sources"]
                .as_object_mut()
                .expect("seeded sources");
            let query = sources.remove("iam.Roles.q").expect("query seed");
            sources.insert(format!("iam.Roles.{identity}"), query);
            fs::write(
                &scenario.mock_state,
                serde_json::to_vec_pretty(&seed).unwrap(),
            )
            .expect("seed the measured module read address");
        }

        scenario.clear_operations();
        assert_success(
            "initial v1 apply",
            &scenario.carina(&["apply", "--auto-approve", "--lock=false", "."]),
        );
        assert_eq!(scenario.resource_attributes()["r"]["identifier"], "a-id");
        assert_eq!(
            scenario.consumer_names(),
            if !case.has_consumer() {
                vec![]
            } else if case.chained() && case.replacement() {
                vec!["c-old-chain"]
            } else {
                vec!["c-old"]
            },
            "initial apply must consume the old input through the input-keyed mock"
        );
        let operations = scenario.operations();
        let lines: Vec<_> = operations.lines().collect();
        let create = lines
            .iter()
            .position(|line| *line == "create test.resource.r")
            .expect("initial create of r");
        for identity in scenario.fresh_reads.keys() {
            let read = lines
                .iter()
                .position(|line| *line == format!("read iam.Roles.{identity}"))
                .expect("initial apply-time read");
            assert!(
                create < read,
                "fresh-create read must follow create r:\n{operations}"
            );
        }

        // The .v2 suffix keeps the second version out of DSL directory loading.
        fs::copy(
            scenario.project.join("main.crn.v2"),
            scenario.project.join("main.crn"),
        )
        .expect("switch main.crn to v2");
        let data_v2 = scenario.project.join("data.crn.v2");
        if data_v2.is_file() {
            fs::copy(data_v2, scenario.project.join("data.crn")).expect("switch data.crn to v2");
        }
        scenario.suffix = true;
        scenario.clear_operations();
        scenario
    }

    fn carina(&self, args: &[&str]) -> Output {
        self.carina_command(args).output().expect("run carina")
    }

    fn carina_command(&self, args: &[&str]) -> Command {
        let binary = std::env::var_os("CARINA_READ_TEST_BIN")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_carina").into());
        let mut command = Command::new(binary);
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env_remove("CLICOLOR_FORCE")
            .args(args);
        if self.suffix {
            command.env("CARINA_MOCK_IDENTIFIER_SUFFIX", "v2");
        }
        command
    }

    fn clear_operations(&self) {
        fs::write(&self.operation_log, "").expect("clear mock operation log");
    }

    fn require_existing_match(&self) {
        self.require_existing_match_for("q");
    }

    fn require_existing_match_for(&self, identity: &str) {
        let mut seed = read_json_file(&self.mock_state);
        seed["data_sources"][format!("iam.Roles.{identity}")]["require_existing_match"] =
            json!(true);
        fs::write(&self.mock_state, serde_json::to_vec_pretty(&seed).unwrap())
            .expect("require a current managed value for q's input");
    }

    fn operations(&self) -> String {
        fs::read_to_string(&self.operation_log).expect("read mock operation log")
    }

    fn resource_attributes(&self) -> BTreeMap<String, Value> {
        read_json_file(&self.project.join("carina.state.json"))["resources"]
            .as_array()
            .expect("state resources")
            .iter()
            .filter(|resource| {
                resource["resource_type"] == "test.resource"
                    && resource["current"]["kind"] == "applied"
            })
            .map(|resource| {
                (
                    resource["identity"]
                        .as_str()
                        .expect("resource identity")
                        .to_owned(),
                    resource["current"]["attributes"].clone(),
                )
            })
            .collect()
    }

    fn consumer_names(&self) -> Vec<String> {
        self.resource_attributes()
            .values()
            .filter_map(|attributes| attributes["name"].as_str())
            .filter(|name| name.starts_with("c-"))
            .map(str::to_owned)
            .collect()
    }
}

fn copy_fixture(source: &Path, destination: &Path) {
    for entry in fs::read_dir(source).expect("read fixture directory") {
        let entry = entry.expect("read fixture entry");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("fixture entry type").is_dir() {
            fs::create_dir(&target).expect("create fixture subdirectory");
            copy_fixture(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy fixture file");
        }
    }
}

fn read_json_file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON fixture/state"))
        .expect("parse JSON fixture/state")
}

fn parse_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("parse plan JSON: {error}\n{}", output_text(output)))
}

fn read_effects(plan: &Value) -> BTreeMap<String, Value> {
    plan["plan"]["effects"]
        .as_array()
        .expect("plan effects")
        .iter()
        .filter_map(|effect| effect.get("Read"))
        .map(|read| {
            (
                read["resource"]["id"]["identity"]
                    .as_str()
                    .expect("read identity")
                    .to_owned(),
                read.clone(),
            )
        })
        .collect()
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed:\n{}",
        output_text(output)
    );
}

#[test]
fn completed_reads_cases5_6_7_replacement_controls_stay_deferred() {
    for (name, count) in [
        ("replace_plain", 1),
        ("replace_chained", 2),
        ("replace_in_module", 1),
    ] {
        for saved in [false, true] {
            let scenario = Scenario::applied_fixture(name);
            let output = scenario.carina(&["plan", "--out", "display.plan.json", "."]);
            assert_success("replacement plan", &output);
            let text = output_text(&output);
            assert!(text.contains(&format!("Plan: {count} to read,")), "{text}");
            assert_eq!(text.matches("(data source)").count(), count, "{text}");
            assert!(!text.contains("Data sources read during plan:"), "{text}");
            scenario.clear_operations();
            let output = if saved {
                scenario.carina(&[
                    "apply",
                    "--auto-approve",
                    "--lock=false",
                    "display.plan.json",
                ])
            } else {
                scenario.carina(&["apply", "--auto-approve", "--lock=false", "."])
            };
            assert_success("replacement apply", &output);
            let expected = if name == "replace_chained" { 6 } else { 5 };
            assert!(
                output_text(&output)
                    .contains(&format!("Apply complete! {expected} changes applied.")),
                "{}",
                output_text(&output)
            );
            let mut checks = Checks::default();
            check_apply(&mut checks, &scenario, "replacement display control");
            checks.finish(name);
        }
    }
}

#[derive(Default)]
struct Checks(Vec<String>);

impl Checks {
    fn check(&mut self, passed: bool, message: String) {
        if !passed {
            self.0.push(message);
        }
    }

    fn finish(self, case: &str) {
        assert!(self.0.is_empty(), "{case}:\n{}", self.0.join("\n\n"));
    }
}

fn check_plan(checks: &mut Checks, scenario: &Scenario, label: &str, output: &Output) {
    assert_success(label, output);
    let case = scenario.case;
    let rendered = output_text(output);
    checks.check(
        if case.replacement() {
            if case.create_before_destroy() {
                rendered.contains("+/- mock.test.resource r")
                    && rendered.contains("create before destroy")
            } else {
                rendered.contains("-/+ mock.test.resource r")
            }
        } else {
            rendered.contains("~ mock.test.resource r")
                && !rendered.contains("-/+ mock.test.resource r")
        },
        format!("{label}: r must have the expected replacement/in-place change:\n{rendered}"),
    );
    let expected_input = if case.updates_read_input() {
        None
    } else if case.name == "replace_user_attribute" {
        Some("name_regex: 'k2'".to_owned())
    } else if case.has_new_upstream() {
        Some(r#"name_regex: "1-${n.identifier}""#.to_owned())
    } else if case.control() {
        Some(format!("name_regex: '{}'", case.old_input))
    } else {
        Some(format!("name_regex: {}", case.input))
    };
    if let Some(expected_input) = expected_input {
        checks.check(
            rendered.contains(&expected_input),
            format!("{label}: q must show {expected_input}:\n{rendered}"),
        );
    }
    if case.updates_read_input() {
        checks.check(
            !rendered.contains("Data sources read during plan:"),
            format!("{label}: changed-input reads must be read at apply, not completed during plan:\n{rendered}"),
        );
    }
    if case.control() {
        checks.check(
            scenario
                .operations()
                .lines()
                .any(|line| line == "read iam.Roles.q"),
            format!("{label}: unchanged input must keep q's plan-time read"),
        );
    } else if case.has_consumer() {
        let consumer = scenario
            .resource_attributes()
            .into_iter()
            .find(|(_, attributes)| {
                attributes["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("c-"))
            })
            .map(|(identity, _)| identity)
            .expect("initial consumer identity");
        checks.check(
            rendered.contains(&format!("-/+ mock.test.resource {consumer}")),
            format!("{label}: create-only consumer must be replaced:\n{rendered}"),
        );
        let plan_section = rendered
            .split_once("Execution Plan:")
            .map_or(rendered.as_str(), |(_, plan)| plan);
        let consumer_block = plan_section
            .lines()
            .skip_while(|line| !line.contains(&format!("mock.test.resource {consumer}")))
            .skip(1)
            .find(|line| line.contains("name:"));
        checks.check(
            consumer_block.is_some_and(|line| line.contains("c-${") || line.contains("known after apply")),
            format!("{label}: c's desired name must depend on q and be known after apply; got {consumer_block:?}:\n{rendered}"),
        );
    }

    let json = scenario.carina(&["plan", "--json", "."]);
    assert_success("JSON plan", &json);
    let plan = parse_json(&json);
    let reads = read_effects(&plan);
    for identity in scenario.fresh_reads.keys() {
        let actual = reads
            .get(identity)
            .and_then(|read| read.pointer("/resource/attributes/name_regex"));
        if case.updates_read_input() {
            // Both provenance tracking and comparing evaluated inputs can meet
            // this contract; neither a folded value nor a reference is required.
            checks.check(
                actual.is_some(),
                format!("{label}: JSON plan must retain Read {identity} with its input"),
            );
        } else {
            let expected = case.expected_read_input(identity);
            checks.check(
                actual == Some(&expected),
                format!("{label}: Read {identity} must retain input {expected}; got {actual:?}"),
            );
        }
        if case.updates_read_input() || case.control() {
            let outcome = plan["data_source_values"]
                .as_array()
                .and_then(|values| {
                    values
                        .iter()
                        .find(|value| value["id"]["identity"] == *identity)
                })
                .and_then(|value| value.pointer("/value/kind"))
                .and_then(Value::as_str);
            let expected = if case.control() {
                "read"
            } else {
                "deferred_to_apply"
            };
            checks.check(
                outcome == Some(expected),
                format!("{label}: JSON read {identity} must be {expected}; got {outcome:?}"),
            );
        }
    }
    if !case.replacement() {
        let update = plan["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|effect| effect.get("Update"))
            .find(|update| update["to"]["id"]["identity"] == "r");
        checks.check(
            update.is_some_and(|update| {
                update["changed_attributes"] == json!([case.changed_attribute])
            }),
            format!(
                "{label}: r must update only {}; got {update:?}",
                case.changed_attribute
            ),
        );
    }
}

fn check_apply(checks: &mut Checks, scenario: &Scenario, label: &str) {
    let case = scenario.case;
    let operations = scenario.operations();
    let lines: Vec<_> = operations.lines().collect();
    let deleted = lines
        .iter()
        .position(|line| *line == "delete test.resource.r");
    let created = lines
        .iter()
        .position(|line| *line == "create test.resource.r");
    let updated = lines
        .iter()
        .position(|line| *line == "update test.resource.r");
    let changed = if case.replacement() {
        checks.check(
            deleted.zip(created).is_some_and(|(delete, create)| {
                if case.create_before_destroy() {
                    create < delete
                } else {
                    delete < create
                }
            }) && updated.is_none(),
            format!("{label}: r must use the planned replacement order:\n{operations}"),
        );
        created
    } else {
        checks.check(
            updated.is_some() && deleted.is_none() && created.is_none(),
            format!("{label}: r must update in place:\n{operations}"),
        );
        updated
    };
    for identity in scenario.fresh_reads.keys() {
        let last_read = lines
            .iter()
            .rposition(|line| *line == format!("read iam.Roles.{identity}"));
        let ordered = if case.control() {
            changed.is_some_and(|change| last_read.is_none_or(|read| read < change))
        } else {
            changed
                .zip(last_read)
                .is_some_and(|(change, read)| change < read)
        };
        checks.check(
            ordered && (!case.control() || last_read.is_some()),
            format!("{label}: LAST read iam.Roles.{identity} must {} r's change; read={last_read:?}, change={changed:?}:\n{operations}", if case.control() { "precede" } else { "follow" }),
        );
    }
    if case.chained() {
        let q = lines.iter().rposition(|line| *line == "read iam.Roles.q");
        let q2 = lines.iter().rposition(|line| *line == "read iam.Roles.q2");
        checks.check(
            q.zip(q2).is_some_and(|(q, q2)| q < q2),
            format!("{label}: q2 must read after q publishes its new names:\n{operations}"),
        );
    }
    if case.create_before_destroy() {
        check_consumer_replacement_order(checks, scenario, label);
    }
    let attributes = scenario.resource_attributes();
    let expected_id = if case.create_before_destroy() {
        "b-v2-id"
    } else if case.replacement() {
        "a-v2-id"
    } else {
        "a-id"
    };
    checks.check(
        attributes
            .get("r")
            .is_some_and(|attributes| attributes["identifier"] == expected_id),
        format!(
            "{label}: r must persist identifier {expected_id}; got {:?}",
            attributes.get("r")
        ),
    );
    if !case.replacement() {
        let path = if case.name == "update_nested_field" {
            "/lifecycle_configuration/transition/storage_class"
        } else {
            "/comment"
        };
        checks.check(
            attributes
                .get("r")
                .and_then(|attributes| attributes.pointer(path))
                == Some(&json!("2")),
            format!(
                "{label}: r must persist {path} = 2; got {:?}",
                attributes.get("r")
            ),
        );
    }
    let expected_name = if case.control() {
        "c-old"
    } else if case.chained() && case.replacement() {
        "c-new-chain"
    } else {
        "c-new"
    };
    let names = scenario.consumer_names();
    checks.check(
        if case.has_consumer() { names == [expected_name] } else { names.is_empty() },
        format!("{label}: c's final name must be {expected_name} from the input-keyed mock; got {names:?}"),
    );
}

fn check_consumer_replacement_order(checks: &mut Checks, scenario: &Scenario, label: &str) {
    let operations = scenario.operations();
    let lines: Vec<_> = operations.lines().collect();
    let create_r = lines
        .iter()
        .position(|line| *line == "create test.resource.r");
    let delete_r = lines
        .iter()
        .position(|line| *line == "delete test.resource.r");
    let delete_c = lines.iter().position(|line| {
        line.starts_with("delete test.resource.")
            && *line != "delete test.resource.r"
            && *line != "delete test.resource.p"
    });
    let create_c = lines.iter().position(|line| {
        line.starts_with("create test.resource.")
            && *line != "create test.resource.r"
            && *line != "create test.resource.p"
            && *line != "create test.resource.n"
    });
    for identity in scenario.fresh_reads.keys() {
        let read = lines
            .iter()
            .rposition(|line| *line == format!("read iam.Roles.{identity}"));
        let mut order = Vec::new();
        if scenario.case.has_new_upstream() {
            order.push(
                lines
                    .iter()
                    .position(|line| *line == "create test.resource.n"),
            );
        }
        order.extend([create_r, read, delete_c, create_c, delete_r]);
        checks.check(
            order
                .into_iter()
                .collect::<Option<Vec<_>>>()
                .is_some_and(|order| order.windows(2).all(|pair| pair[0] < pair[1])),
            format!("{label}: expected {}create r, LAST read {identity}, delete c, create c, delete r:\n{operations}", if scenario.case.has_new_upstream() { "create n, " } else { "" }),
        );
    }
}

fn changed_input_case(case: &'static str) {
    // Accumulate failures so a red row exercises text/JSON plans and both apply
    // paths even when the first plan assertion exposes the regression.
    let mut checks = Checks::default();
    let mut final_states = Vec::new();
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture(case);
        let label = if saved { "saved plan" } else { "live plan" };
        let plan = if saved {
            scenario.carina(&["plan", "--out", "change.plan", "."])
        } else {
            scenario.carina(&["plan", "."])
        };
        check_plan(&mut checks, &scenario, label, &plan);
        if !saved || !scenario.case.control() {
            scenario.clear_operations();
        }
        let apply = if saved {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "change.plan"])
        } else {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "."])
        };
        checks.check(
            apply.status.success(),
            format!("{label}: apply failed:\n{}", output_text(&apply)),
        );
        check_apply(&mut checks, &scenario, label);
        final_states.push(scenario.resource_attributes());
    }
    checks.check(
        final_states[0] == final_states[1],
        format!("live and saved-plan apply must persist the same resource attributes; live={:#?}; saved={:#?}", final_states[0], final_states[1]),
    );
    checks.finish(case);
}

#[test]
fn replace_plain() {
    changed_input_case("replace_plain");
}

struct Issue4677Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
    operation_log: PathBuf,
}

impl Issue4677Scenario {
    fn new(case: &str) -> Self {
        let temp = tempfile::tempdir().expect("create E1 project");
        let project = temp.path().to_path_buf();
        copy_fixture(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/read_after_replace/issue_4677")
                .join(case),
            &project,
        );
        Self {
            mock_state: project.join("mock-provider-state.json"),
            operation_log: project.join("mock-operations.log"),
            project,
            _temp: temp,
        }
    }

    fn carina(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .args(args)
            .output()
            .expect("run E1 carina")
    }

    fn seed(&self) {
        assert_success("E1 init", &self.carina(&["init", "."]));
        assert_success(
            "E1 initial apply",
            &self.carina(&["apply", "--auto-approve", "--lock=false", "."]),
        );
        fs::copy(
            self.project.join("main.crn.v2"),
            self.project.join("main.crn"),
        )
        .expect("switch E1 fixture to v2");
        self.clear_operations();
    }

    fn clear_operations(&self) {
        fs::write(&self.operation_log, "").expect("clear E1 operations");
    }

    fn operations(&self) -> String {
        fs::read_to_string(&self.operation_log).expect("read E1 operations")
    }

    fn attributes(&self, identity: &str) -> Value {
        read_json_file(&self.project.join("carina.state.json"))["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["identity"] == identity)
            .unwrap_or_else(|| panic!("missing state row {identity}"))["current"]["attributes"]
            .clone()
    }

    fn check_rejection(&self, checks: &mut Checks, expected: &[&str], forbidden: &[&str]) {
        let state = fs::read(self.project.join("carina.state.json")).unwrap();
        let provider = fs::read(&self.mock_state).unwrap();
        for args in [
            vec!["plan", "."],
            vec!["plan", "--json", "."],
            vec!["plan", "--out", "rejected.plan.json", "."],
            vec!["apply", "--auto-approve", "--lock=false", "."],
        ] {
            self.clear_operations();
            let output = self.carina(&args);
            let rendered = output_text(&output);
            checks.check(
                !output.status.success(),
                format!("{args:?} must reject the plan:\n{rendered}"),
            );
            for fragment in expected {
                checks.check(
                    rendered.contains(fragment),
                    format!("{args:?} must explain {fragment:?}:\n{rendered}"),
                );
            }
            for fragment in forbidden {
                checks.check(
                    !rendered.contains(fragment),
                    format!("{args:?} must preserve the existing error without {fragment:?}:\n{rendered}"),
                );
            }
            checks.check(
                !self.project.join("rejected.plan.json").exists(),
                format!("{args:?} must not save an executable rejected plan"),
            );
            let operations = self.operations();
            checks.check(
                !operations.lines().any(|line| {
                    line.starts_with("create ")
                        || line.starts_with("update ")
                        || line.starts_with("delete ")
                }),
                format!("{args:?} must not mutate provider resources:\n{operations}"),
            );
            checks.check(
                fs::read(self.project.join("carina.state.json")).unwrap() == state
                    && fs::read(&self.mock_state).unwrap() == provider,
                format!("{args:?} must preserve backend and provider state"),
            );
        }
    }
}

fn issue_4677_e1(case: &str, reason: &str) {
    let scenario = Issue4677Scenario::new(case);
    scenario.seed();
    let mut checks = Checks::default();
    scenario.check_rejection(
        &mut checks,
        &[
            "mock.test.resource.r",
            "must be replaced before it is deleted (create before destroy)",
            reason,
            "\"name\" = \"a\" is unique",
            "name_prefix = \"a-\"",
            "or change \"name\" in this same change",
        ],
        &[],
    );
    checks.finish(case);
}

#[test]
fn issue_4677_t1_plain_updateable_consumer_e1() {
    issue_4677_e1(
        "t1_plain_updateable_consumer_e1",
        "mock.test.resource.d refers to it",
    );
}

#[test]
fn issue_4677_t2_plain_create_only_consumer_e1() {
    issue_4677_e1(
        "t2_plain_create_only_consumer_e1",
        "mock.test.resource.d refers to it",
    );
}

#[test]
fn issue_4677_t3_plain_read_consumer_e1() {
    issue_4677_e1(
        "t3_plain_read_consumer_e1",
        "mock.test.resource.d refers to it",
    );
}

#[test]
fn issue_4677_t8_identifier_only_consumer_e1() {
    issue_4677_e1(
        "t8_identifier_only_consumer_e1",
        "mock.test.resource.d refers to it",
    );
}

#[test]
fn issue_4677_t11_explicit_false_consumer_e1() {
    issue_4677_e1(
        "t11_explicit_false_consumer_e1",
        "mock.test.resource.d refers to it",
    );
}

#[test]
fn issue_4677_t12_explicit_true_without_consumer_e1() {
    issue_4677_e1(
        "t12_explicit_true_without_consumer_e1",
        "create_before_destroy = true",
    );
}

fn issue_4677_valid_replacement(case: &str, create_first: bool, name: &str) {
    for saved in [false, true] {
        let scenario = Issue4677Scenario::new(case);
        scenario.seed();
        let plan = scenario.carina(&["plan", "--out", "change.plan.json", "."]);
        assert_success("valid E1 control plan", &plan);
        let rendered = output_text(&plan);
        assert!(
            rendered.contains(if create_first {
                "+/- mock.test.resource r"
            } else {
                "-/+ mock.test.resource r"
            }),
            "{rendered}"
        );
        scenario.clear_operations();
        let apply = scenario.carina(&[
            "apply",
            "--auto-approve",
            "--lock=false",
            if saved { "change.plan.json" } else { "." },
        ]);
        assert_success("valid E1 control apply", &apply);
        let operations = scenario.operations();
        let lines: Vec<_> = operations.lines().collect();
        let create = lines
            .iter()
            .position(|line| *line == "create test.resource.r")
            .unwrap();
        let delete = lines
            .iter()
            .position(|line| *line == "delete test.resource.r")
            .unwrap();
        assert_eq!(create < delete, create_first, "{operations}");
        assert_eq!(scenario.attributes("r")["name"], name);
        let state = read_json_file(&scenario.project.join("carina.state.json"));
        for row in state["resources"].as_array().unwrap() {
            assert!(
                row["name_overrides"]
                    .as_object()
                    .is_none_or(|map| map.is_empty()),
                "{row:#}"
            );
        }
        if case.starts_with("t6_") {
            assert_eq!(scenario.attributes("d")["comment"], name);
            let update_d = lines
                .iter()
                .position(|line| *line == "update test.resource.d")
                .expect("update d with the new name");
            assert!(create < update_d && update_d < delete, "{operations}");
            assert!(!lines.contains(&"create test.resource.d"), "{operations}");
        } else if case.starts_with("t7_") {
            assert_eq!(scenario.attributes("d")["name"], format!("d-{name}"));
            let delete_d = lines
                .iter()
                .position(|line| *line == "delete test.resource.d")
                .unwrap();
            let create_d = lines
                .iter()
                .position(|line| *line == "create test.resource.d")
                .unwrap();
            assert!(
                create < delete_d && delete_d < create_d && create_d < delete,
                "{operations}"
            );
        }
        let clean = scenario.carina(&["plan", "."]);
        assert_success("valid E1 control convergence", &clean);
        assert!(
            output_text(&clean).contains("No changes."),
            "{}",
            output_text(&clean)
        );
    }
}

#[test]
fn issue_4677_t5_plain_delete_first_keeps_name() {
    issue_4677_valid_replacement("t5_plain_delete_first_keeps_name", false, "a");
}

#[test]
fn issue_4677_t6_changed_name_updateable_consumer() {
    issue_4677_valid_replacement("t6_changed_name_updateable_consumer", true, "a2");
}

#[test]
fn issue_4677_t7_changed_name_create_only_consumer() {
    issue_4677_valid_replacement("t7_changed_name_create_only_consumer", true, "a2");
}

fn issue_4677_protected(case: &str, identity: &str) {
    let scenario = Issue4677Scenario::new(case);
    scenario.seed();
    let mut checks = Checks::default();
    scenario.check_rejection(
        &mut checks,
        &[identity, "prevent_destroy"],
        &["must be replaced before it is deleted"],
    );
    checks.finish(case);
}

#[test]
fn issue_4677_t9_producer_prevent_destroy() {
    issue_4677_protected("t9_producer_prevent_destroy", "mock.test.resource.r");
}

#[test]
fn issue_4677_t10_consumer_prevent_destroy() {
    issue_4677_protected("t10_consumer_prevent_destroy", "mock.test.resource.d");
}

#[test]
fn issue_4677_n1_plain_existing_unchanged() {
    let scenario = Issue4677Scenario::new("n1_plain_existing_unchanged");
    scenario.seed();
    for args in [
        vec!["plan", "."],
        vec!["plan", "--out", "unchanged.plan.json", "."],
    ] {
        let plan = scenario.carina(&args);
        assert_success("unchanged plain-name plan", &plan);
        assert!(
            output_text(&plan).contains("No changes."),
            "{}",
            output_text(&plan)
        );
    }
    let json = scenario.carina(&["plan", "--json", "."]);
    assert_success("unchanged plain-name JSON plan", &json);
    assert_eq!(parse_json(&json)["plan"]["effects"], json!([]));
    assert!(
        !scenario
            .operations()
            .lines()
            .any(|line| line.starts_with("create ")
                || line.starts_with("delete ")
                || line.starts_with("update "))
    );
}

#[test]
fn issue_4677_n2_other_unique_name_classes() {
    for (class, resource_type) in [
        ("coexisting", "creation_constrained"),
        ("conflicting", "creation_conflicting"),
    ] {
        for create_first in [false, true] {
            for saved in [false, true] {
                let scenario = Issue4677Scenario::new(&format!("n2_{class}"));
                if !create_first {
                    for file in ["main.crn", "main.crn.v2"] {
                        let path = scenario.project.join(file);
                        fs::write(
                            &path,
                            fs::read_to_string(&path).unwrap().replace(
                                "create_before_destroy = true",
                                "create_before_destroy = false",
                            ),
                        )
                        .unwrap();
                    }
                }
                scenario.seed();
                if class == "conflicting" && create_first {
                    let mut checks = Checks::default();
                    scenario.check_rejection(
                        &mut checks,
                        &[
                            "does not support create_before_destroy",
                            "replacement cannot coexist with the original",
                        ],
                        &[],
                    );
                    checks.finish("N2 conflicting");
                    continue;
                }
                let plan = scenario.carina(&["plan", "--out", "change.plan.json", "."]);
                assert_success("N2 plan", &plan);
                scenario.clear_operations();
                let apply = scenario.carina(&[
                    "apply",
                    "--auto-approve",
                    "--lock=false",
                    if saved { "change.plan.json" } else { "." },
                ]);
                assert_success("N2 apply", &apply);
                let operations = scenario.operations();
                let lines: Vec<_> = operations.lines().collect();
                let create = lines
                    .iter()
                    .position(|line| *line == format!("create test.{resource_type}.r"))
                    .unwrap();
                let delete = lines
                    .iter()
                    .position(|line| *line == format!("delete test.{resource_type}.r"))
                    .unwrap();
                assert_eq!(create < delete, create_first, "{operations}");
                assert_eq!(scenario.attributes("r")["name"], "a");
                assert_eq!(scenario.attributes("r")["generation"], 2);
                let clean = scenario.carina(&["plan", "."]);
                assert_success("N2 convergence", &clean);
                assert!(
                    output_text(&clean).contains("No changes."),
                    "{}",
                    output_text(&clean)
                );
            }
        }
    }
}

#[test]
fn replace_read_without_create_only_consumer() {
    changed_input_case("replace_read_without_create_only_consumer");
}

#[test]
fn replace_chained() {
    changed_input_case("replace_chained");
}

#[test]
fn replace_via_let() {
    changed_input_case("replace_via_let");
}

#[test]
fn replace_in_module() {
    changed_input_case("replace_in_module");
}

#[test]
fn replace_cascade() {
    changed_input_case("replace_cascade");
}

#[test]
fn inplace_control() {
    // Updating comment does not change the provider-populated identifier input.
    changed_input_case("inplace_control");
}

#[test]
fn deferred_read_uses_post_update_provider_value() {
    let mut checks = Checks::default();
    for (saved, via_module) in [(false, false), (false, true), (true, false), (true, true)] {
        let scenario = Scenario::applied_fixture("inplace_control");
        let label = match (saved, via_module) {
            (false, false) => "direct live apply",
            (false, true) => "module live apply",
            (true, false) => "direct saved plan",
            (true, true) => "module saved plan",
        };
        let main = scenario.project.join("main.crn");
        let mut config = fs::read_to_string(&main).unwrap();
        config.push_str("\nlet n = mock.test.resource { name = \"new\" }\n");
        fs::write(main, config).unwrap();
        let input = if via_module {
            let module = scenario.project.join("mod");
            fs::create_dir(&module).unwrap();
            fs::write(
                module.join("main.crn"),
                "arguments { upstream_id: String }\nattributes { rid = upstream_id }\n",
            )
            .unwrap();
            "m.rid"
        } else {
            "r.identifier"
        };
        fs::write(
            scenario.project.join("data.crn"),
            format!(
                r#"
{}
let q = read mock.iam.Roles {{
  name_regex = {input}
  names = [n.identifier]
}}
mock.test.resource {{ name = "c-${{q.names[0]}}" }}
"#,
                if via_module {
                    "let forward = use { source = \"./mod\" }\nlet m = forward { upstream_id = r.identifier }"
                } else {
                    ""
                }
            ),
        )
        .unwrap();
        let mut seed = read_json_file(&scenario.mock_state);
        seed["data_sources"]["iam.Roles.q"]["names_by_name_regex"]["after-update"] = json!(["new"]);
        fs::write(
            &scenario.mock_state,
            serde_json::to_vec_pretty(&seed).unwrap(),
        )
        .unwrap();
        let displayed = if saved {
            scenario.carina(&["plan", "--out", "change.plan", "."])
        } else {
            scenario.carina(&["plan", "."])
        };
        assert_success(label, &displayed);
        let rendered = output_text(&displayed);
        let expected_read_input = if via_module {
            "name_regex: m.rid"
        } else {
            "name_regex: r.identifier"
        };
        assert!(
            rendered.contains(expected_read_input),
            "{label}: plan must render q's structural input:\n{rendered}"
        );
        let plan = if saved {
            let plan = read_json_file(&scenario.project.join("change.plan"));
            let origin = plan["data_source_origins"]
                .as_array()
                .unwrap()
                .iter()
                .find(|source| source["id"]["identity"] == "q")
                .unwrap();
            assert_eq!(
                origin["attributes"]["name_regex"],
                if via_module {
                    json!({"ResourceRef": {"path": {"binding": "m", "attribute": "rid"}}})
                } else {
                    json!({"ResourceRef": {"path": {"binding": "r", "attribute": "identifier"}}})
                },
                "saved execution origins must retain the structural input"
            );
            plan
        } else {
            let plan = scenario.carina(&["plan", "--json", "."]);
            assert_success("deferred-read update JSON plan", &plan);
            parse_json(&plan)
        };
        let effects = plan["plan"]["effects"].as_array().unwrap();
        assert!(
            effects
                .iter()
                .any(|effect| effect["Update"]["to"]["id"]["identity"] == "r")
        );
        assert!(
            effects
                .iter()
                .any(|effect| effect["Create"]["id"]["identity"] == "n")
        );
        assert!(
            plan["data_source_values"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| {
                    value["id"]["identity"] == "q" && value["value"]["kind"] == "deferred_to_apply"
                })
        );
        scenario.clear_operations();
        let trace = scenario.project.join("update-trace.log");
        let stdout = scenario.project.join("apply.stdout");
        let stderr = scenario.project.join("apply.stderr");
        let mut apply = scenario
            .carina_command(&[
                "apply",
                "--auto-approve",
                "--lock=false",
                if saved { "change.plan" } else { "." },
            ])
            .env("CARINA_MOCK_UPDATE_TRACE_PATH", &trace)
            .env("CARINA_MOCK_UPDATE_DELAY_MS", "3000")
            .stdout(fs::File::create(&stdout).unwrap())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        while !fs::read_to_string(&trace).is_ok_and(|trace| trace.contains("start"))
            || !scenario.operations().contains("create test.resource.n")
        {
            assert!(
                apply.try_wait().unwrap().is_none(),
                "apply exited before updating r: {}",
                fs::read_to_string(&stderr).unwrap()
            );
            // wall-clock-ok: hang guard for a real child-process apply reaching its update.
            assert!(started.elapsed().as_secs() < 60, "r update did not start");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // The mock pauses before loading the update's service snapshot. Change
        // its provider-populated output now so the update returns the new value.
        let mut seed = read_json_file(&scenario.mock_state);
        let resource = seed["states"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .find(|attributes| attributes["name"] == "a")
            .unwrap();
        resource["identifier"] = json!("after-update");
        fs::write(
            &scenario.mock_state,
            serde_json::to_vec_pretty(&seed).unwrap(),
        )
        .unwrap();
        assert!(
            !fs::read_to_string(&trace).unwrap().contains("finish"),
            "provider snapshot must change before the update completes"
        );
        let status = apply.wait().unwrap();
        checks.check(
            status.success(),
            format!(
                "{label}: apply failed: {}",
                fs::read_to_string(stderr).unwrap()
            ),
        );
        let attributes = scenario.resource_attributes();
        checks.check(
            attributes["r"]["identifier"] == "after-update",
            format!("{label}: r must publish its refreshed output: {attributes:#?}"),
        );
        checks.check(
            scenario.consumer_names() == ["c-new"],
            format!("{label}: q must use r's post-update output: {attributes:#?}"),
        );
        let operations = scenario.operations();
        let lines = operations.lines().collect::<Vec<_>>();
        let update = lines
            .iter()
            .position(|line| *line == "update test.resource.r");
        let read = lines.iter().rposition(|line| *line == "read iam.Roles.q");
        checks.check(
            update.zip(read).is_some_and(|(update, read)| update < read),
            format!("{label}: q must read after r's update: {operations}"),
        );
    }
    checks.finish("deferred_read_uses_post_update_provider_value");
}

#[test]
fn moved_upstream_is_not_a_replacement() {
    let scenario = Scenario::applied_fixture("moved_upstream_is_not_a_replacement");
    let before = scenario.resource_attributes();
    let consumer = before
        .iter()
        .find(|(_, attributes)| attributes["name"] == "c-old")
        .map(|(identity, _)| identity)
        .expect("initial anonymous consumer");
    let mut checks = Checks::default();

    let plan = scenario.carina(&["plan", "."]);
    assert_success("moved upstream plan", &plan);
    let rendered = output_text(&plan);
    checks.check(
        rendered.contains("-> mock.test.resource r2 (moved from: r)"),
        format!("r must move to r2:\n{rendered}"),
    );
    checks.check(
        rendered.contains("0 to add, 0 to change, 0 to destroy, 1 to move.")
            && !rendered.contains(&format!("-/+ mock.test.resource {consumer}"))
            && !rendered.contains(&format!("+/- mock.test.resource {consumer}")),
        format!("moving r must not replace the consumer:\n{rendered}"),
    );
    checks.check(
        rendered.contains("name_regex: 'a-id'")
            && !rendered.contains("known after apply")
            && !rendered.to_lowercase().contains("warning"),
        format!(
            "q must stay plan-time with the concrete input and no ordering warning:\n{rendered}"
        ),
    );
    checks.check(
        scenario
            .operations()
            .lines()
            .any(|line| line == "read iam.Roles.q"),
        "q must be read during planning".to_owned(),
    );

    let json = scenario.carina(&["plan", "--json", "."]);
    assert_success("moved upstream JSON plan", &json);
    let json = parse_json(&json);
    let reads = read_effects(&json);
    checks.check(
        reads
            .get("q")
            .and_then(|read| read.pointer("/resource/attributes/name_regex"))
            == Some(&json!({"String": "a-id"})),
        format!("q must retain its concrete input:\n{reads:#?}"),
    );
    let values = &json["data_source_values"];
    checks.check(
        values.as_array().is_some_and(|values| {
            values.len() == 1
                && values[0]["id"]["identity"] == "q"
                && values[0]["value"]["kind"] == "read"
        }),
        format!("q must keep its completed plan-time read:\n{values:#}"),
    );
    let effects = &json["plan"]["effects"];
    checks.check(
        effects.as_array().is_some_and(|effects| {
            effects.len() == 2
                && effects.iter().any(|effect| {
                    effect["Move"]["from"]["identity"] == "r"
                        && effect["Move"]["to"]["identity"] == "r2"
                })
        }),
        format!("r's move must be the only managed-resource effect:\n{effects:#}"),
    );

    scenario.clear_operations();
    let apply = scenario.carina(&["apply", "--auto-approve", "--lock=false", "."]);
    assert_success("moved upstream live apply", &apply);
    let operations = scenario.operations();
    checks.check(
        !operations
            .lines()
            .any(|line| line.starts_with("delete ") || line.starts_with("create ")),
        format!("moving r must not delete or create the consumer:\n{operations}"),
    );
    let after = scenario.resource_attributes();
    checks.check(
        after.get("r2") == before.get("r") && !after.contains_key("r"),
        format!("r2 must retain r's attributes:\n{after:#?}"),
    );
    checks.check(
        after.get(consumer) == before.get(consumer) && after.len() == before.len(),
        format!("the anonymous consumer's identity and attributes must be unchanged:\n{after:#?}"),
    );
    checks.finish("moved_upstream_is_not_a_replacement");
}

#[test]
fn replace_user_attribute() {
    changed_input_case("replace_user_attribute");
}

#[test]
fn replace_with_new_upstream_read_uses_create_before_destroy() {
    // On main, apply failed with "read mock.iam.Roles.q: dependency cycle".
    changed_input_case("replace_with_new_upstream_read_uses_create_before_destroy");
}

#[test]
fn update_other_attribute_control() {
    // Updating comment must not defer a read of the unchanged replacement_key.
    changed_input_case("update_other_attribute_control");
}

#[test]
fn unaffected_read_error_still_reported() {
    let scenario = Scenario::applied_fixture("update_input_attribute");
    scenario.require_existing_match();
    fs::write(
        scenario.project.join("data.crn"),
        r#"
let q = read mock.iam.Roles {
  name_regex = "missing-literal"
}
mock.test.resource {
  name = "c-${q.names[0]}"
}
"#,
    )
    .expect("replace q's input with a literal without managed dependencies");
    let plan = scenario.carina(&["plan", "."]);
    let rendered = output_text(&plan);
    let mut checks = Checks::default();
    checks.check(
        !plan.status.success(),
        format!("literal read error must still fail plan:\n{rendered}"),
    );
    checks.check(
        rendered.contains("mock data-source name_regex has no existing managed value match"),
        format!("the provider's read error must still be reported:\n{rendered}"),
    );
    checks.check(
        scenario
            .operations()
            .lines()
            .any(|line| line == "read iam.Roles.q"),
        "the unaffected read must still run during planning".to_owned(),
    );
    checks.finish("unaffected_read_error_still_reported");
}

#[test]
fn update_input_attribute() {
    changed_input_case("update_input_attribute");
}

#[test]
fn update_via_let() {
    changed_input_case("update_via_let");
}

#[test]
fn update_via_module_argument() {
    changed_input_case("update_via_module_argument");
}

#[test]
fn update_in_interpolation() {
    changed_input_case("update_in_interpolation");
}

#[test]
fn update_nested_field() {
    changed_input_case("update_nested_field");
}

#[test]
fn update_chained() {
    changed_input_case("update_chained");
}

#[test]
fn update_read_errors_before_change() {
    let scenario = Scenario::applied_fixture("update_input_attribute");
    scenario.require_existing_match();
    let mut checks = Checks::default();
    let plan = scenario.carina(&["plan", "."]);
    let rendered = output_text(&plan);
    checks.check(
        plan.status.success(),
        format!("plan must succeed:\n{rendered}"),
    );
    checks.check(
        !rendered.to_lowercase().contains("error") && !rendered.to_lowercase().contains("warning"),
        format!("plan must not report the premature read failure:\n{rendered}"),
    );
    checks.check(
        rendered.contains("<= mock.iam.Roles q"),
        format!("plan must show q as a read at apply:\n{rendered}"),
    );
    let json = scenario.carina(&["plan", "--json", "."]);
    checks.check(
        json.status.success(),
        format!("JSON plan must succeed:\n{}", output_text(&json)),
    );
    if json.status.success() {
        let plan = parse_json(&json);
        checks.check(
            read_effects(&plan).contains_key("q"),
            "JSON plan must contain q's apply-time Read effect".to_owned(),
        );
        checks.check(
            plan["data_source_values"].as_array().is_some_and(|values| {
                values.iter().any(|value| {
                    value["id"]["identity"] == "q" && value["value"]["kind"] == "deferred_to_apply"
                })
            }),
            "JSON plan must defer q after holding its premature read error".to_owned(),
        );
    }

    // Exercise live apply even when the first-pass text and JSON plans fail.
    scenario.clear_operations();
    let apply = scenario.carina(&["apply", "--auto-approve", "--lock=false", "."]);
    checks.check(
        apply.status.success(),
        format!("live apply must succeed:\n{}", output_text(&apply)),
    );
    check_apply(
        &mut checks,
        &scenario,
        "live apply after premature read error",
    );
    checks.finish("update_read_errors_before_change");
}

#[test]
fn no_change_control() {
    let mut checks = Checks::default();
    let mut final_states = Vec::new();
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture("no_change_control");
        let label = if saved { "saved plan" } else { "live plan" };
        let before = scenario.resource_attributes();
        let plan = if saved {
            scenario.carina(&["plan", "--out", "unchanged.plan", "."])
        } else {
            scenario.carina(&["plan", "."])
        };
        checks.check(
            plan.status.success() && output_text(&plan).contains("No changes."),
            format!(
                "{label}: unchanged configuration must have no managed changes:\n{}",
                output_text(&plan)
            ),
        );
        checks.check(
            scenario
                .operations()
                .lines()
                .any(|line| line == "read iam.Roles.q"),
            format!("{label}: unchanged input must keep q's plan-time read"),
        );
        let json = scenario.carina(&["plan", "--json", "."]);
        checks.check(
            json.status.success(),
            format!(
                "{label}: unchanged JSON plan must succeed:\n{}",
                output_text(&json)
            ),
        );
        if json.status.success() {
            let plan = parse_json(&json);
            checks.check(
                plan["plan"]["effects"].as_array().is_some_and(|effects| {
                    effects.iter().all(|effect| effect.get("Read").is_some())
                }),
                format!("{label}: unchanged JSON plan must have no managed effects"),
            );
            checks.check(
                plan["data_source_values"].as_array().is_some_and(|values| {
                    values.iter().any(|value| {
                        value["id"]["identity"] == "q" && value["value"]["kind"] == "read"
                    })
                }),
                format!("{label}: JSON plan must mark q as read during plan"),
            );
        }
        scenario.clear_operations();
        let apply = scenario.carina(&[
            "apply",
            "--auto-approve",
            "--lock=false",
            if saved { "unchanged.plan" } else { "." },
        ]);
        checks.check(
            apply.status.success(),
            format!(
                "{label}: unchanged apply must succeed:\n{}",
                output_text(&apply)
            ),
        );
        let operations = scenario.operations();
        checks.check(
            !operations.lines().any(|line| {
                line.starts_with("create ")
                    || line.starts_with("update ")
                    || line.starts_with("delete ")
            }),
            format!("{label}: unchanged apply must not mutate managed resources:\n{operations}"),
        );
        let read = operations.lines().any(|line| line == "read iam.Roles.q");
        checks.check(
            read != saved,
            format!("{label}: only live planning may read q; saved apply must reuse its plan-time result:\n{operations}"),
        );
        let after = scenario.resource_attributes();
        checks.check(
            after == before && scenario.consumer_names() == ["c-old"],
            format!("{label}: unchanged apply must preserve r and c-old; got {after:?}"),
        );
        final_states.push(after);
    }
    checks.check(
        final_states[0] == final_states[1],
        "unchanged live and saved-plan apply must persist the same resource attributes".to_owned(),
    );
    checks.finish("no_change_control");
}

#[test]
fn replace_read_errors_before_change() {
    let mut checks = Checks::default();
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture("replace_user_attribute");
        scenario.require_existing_match();
        let plan = if saved {
            scenario.carina(&["plan", "--out", "change.plan", "."])
        } else {
            scenario.carina(&["plan", "."])
        };
        let rendered = output_text(&plan);
        assert_success("replacement error-holding plan", &plan);
        checks.check(
            rendered.contains("+/- mock.test.resource r")
                && rendered.contains("create before destroy"),
            format!("r must create before destroy through the folded read:\n{rendered}"),
        );
        checks.check(
            !rendered.to_lowercase().contains("error")
                && !rendered.to_lowercase().contains("warning"),
            format!("plan must discard the premature read failure:\n{rendered}"),
        );
        checks.check(
            rendered.contains("<= mock.iam.Roles q") && rendered.contains("name_regex: 'k2'"),
            format!("q must be read at apply with the concrete folded input:\n{rendered}"),
        );
        let json = scenario.carina(&["plan", "--json", "."]);
        assert_success("JSON replacement error-holding plan", &json);
        checks.check(
            read_effects(&parse_json(&json))["q"]["resource"]["attributes"]["name_regex"]
                == json!({"String": "k2"}),
            "the failed provisional read must become a deferred Read in JSON".to_owned(),
        );
        scenario.clear_operations();
        let apply = if saved {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "change.plan"])
        } else {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "."])
        };
        assert_success("replacement error-holding apply", &apply);
        check_apply(
            &mut checks,
            &scenario,
            if saved { "saved plan" } else { "live apply" },
        );
    }
    checks.finish("replace_read_errors_before_change");
}

#[test]
fn replace_consumer_create_only_is_replaced() {
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture_with_consumer("replace_plain", Some(false));
        let plan = if saved {
            scenario.carina(&["plan", "--out", "change.plan", "."])
        } else {
            scenario.carina(&["plan", "."])
        };
        assert_success("pinned consumer plan", &plan);
        let rendered = output_text(&plan);
        assert!(
            rendered.contains("+/- mock.test.resource r")
                && rendered.contains("create before destroy"),
            "{rendered}"
        );
        assert!(rendered.contains("-/+ mock.test.resource c"), "{rendered}");
        assert!(
            rendered.contains("name: 'c-old' → \"c-${q.names[0]}\""),
            "{rendered}"
        );
        scenario.clear_operations();
        let apply = if saved {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "change.plan"])
        } else {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "."])
        };
        assert_success("pinned consumer apply", &apply);
        let operations = scenario.operations();
        let lines: Vec<_> = operations.lines().collect();
        let delete = lines
            .iter()
            .position(|line| *line == "delete test.resource.c")
            .expect("delete c");
        let create = lines
            .iter()
            .position(|line| *line == "create test.resource.c")
            .expect("create c");
        assert!(delete < create, "{operations}");
        let mut checks = Checks::default();
        check_consumer_replacement_order(&mut checks, &scenario, "pinned consumer");
        checks.finish("replace_consumer_create_only_is_replaced");
        assert_eq!(scenario.resource_attributes()["c"]["name"], "c-old");
    }
}

#[test]
fn replace_consumer_prevent_destroy_fails_plan() {
    let scenario = Scenario::applied_fixture_with_consumer("replace_plain", Some(true));
    let plan = scenario.carina(&["plan", "."]);
    let rendered = output_text(&plan);
    assert!(!plan.status.success(), "{rendered}");
    assert!(rendered.contains("prevent_destroy"), "{rendered}");
    assert!(
        !scenario
            .operations()
            .lines()
            .any(|line| line.starts_with("delete ") || line.starts_with("create "))
    );
}

#[test]
fn replace_read_iterable_becomes_apply_time() {
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture_with_config("replace_user_attribute", None, true);
        let plan = if saved {
            scenario.carina(&["plan", "--out", "change.plan", "."])
        } else {
            scenario.carina(&["plan", "."])
        };
        assert_success("replacement read iterable plan", &plan);
        let rendered = output_text(&plan);
        assert!(
            rendered.contains("+/- mock.test.resource r")
                && rendered.contains("create before destroy"),
            "{rendered}"
        );
        let json = scenario.carina(&["plan", "--json", "."]);
        assert_success("replacement read iterable JSON plan", &json);
        let json = parse_json(&json);
        assert!(
            json["plan"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .any(|effect| effect.get("DeferredReplace").is_some()),
            "existing loop children must be retained as an apply-time replacement: {json:#}"
        );
        scenario.clear_operations();
        let apply = if saved {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "change.plan"])
        } else {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "."])
        };
        assert_success("replacement read iterable apply", &apply);
        let operations = scenario.operations();
        let lines: Vec<_> = operations.lines().collect();
        let create = lines
            .iter()
            .position(|line| *line == "create test.resource.r")
            .expect("new r create");
        let read = lines
            .iter()
            .rposition(|line| *line == "read iam.Roles.q")
            .expect("apply-time q read");
        assert!(
            create < read,
            "deferred iterable must use the new resource: {operations}"
        );
        let delete = lines
            .iter()
            .position(|line| *line == "delete test.resource.r")
            .expect("old r delete");
        assert!(read < delete, "{operations}");
        assert_eq!(scenario.consumer_names(), ["c-new"]);
    }
}

#[test]
fn replace_chained_read_errors_are_held() {
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture("replace_chained");
        scenario.require_existing_match_for("q2");
        // q returns "old" provisionally, which matches no existing object.
        // After replacement it returns "new", matching r's new comment.
        fs::write(
            scenario.project.join("main.crn"),
            r#"
let r = mock.test.resource { name = "b" replacement_key = "k2" comment = "new" }
"#,
        )
        .unwrap();
        let plan = if saved {
            scenario.carina(&["plan", "--out", "change.plan", "."])
        } else {
            scenario.carina(&["plan", "."])
        };
        assert_success("chained held read-error plan", &plan);
        let rendered = output_text(&plan).to_lowercase();
        assert!(
            !rendered.contains("error") && !rendered.contains("warning"),
            "{rendered}"
        );
        scenario.clear_operations();
        let apply = if saved {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "change.plan"])
        } else {
            scenario.carina(&["apply", "--auto-approve", "--lock=false", "."])
        };
        assert_success("chained held read-error apply", &apply);
        let mut checks = Checks::default();
        check_apply(
            &mut checks,
            &scenario,
            if saved { "saved plan" } else { "live apply" },
        );
        checks.finish("replace_chained_read_errors_are_held");
    }
}

#[test]
fn issue_4677_t4_plain_module_consumer_e1() {
    issue_4677_e1(
        "t4_plain_module_consumer_e1",
        "mock.test.resource.d refers to it",
    );
}

#[test]
fn fix1_unrelated_input_error_does_not_suppress_unique_name_e1() {
    let s = Issue4677Scenario::new("t1_plain_updateable_consumer_e1");
    s.seed();
    let main = s.project.join("main.crn");
    fs::write(
        &main,
        format!(
            "{}\nmock.test.creation_constrained {{ name = '192.168.1.1' }}\n",
            fs::read_to_string(&main).unwrap()
        ),
    )
    .unwrap();
    let mut checks = Checks::default();
    s.check_rejection(
        &mut checks,
        &[
            "mock.name.not_ipv4",
            "mock.test.resource.r",
            "mock.test.resource.d refers to it",
            "\"name\" = \"a\" is unique",
        ],
        &[],
    );
    checks.finish("unrelated input-rule error plus E1");
}
