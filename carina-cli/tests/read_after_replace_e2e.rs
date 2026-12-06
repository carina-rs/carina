//! Regressions for reads of values changed by this plan (carina#4656).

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
            "update_in_interpolation" => ("'^${r.comment}$'", "^1$", "comment"),
            "update_nested_field" => (
                "r.lifecycle_configuration.transition.storage_class",
                "1",
                "lifecycle_configuration",
            ),
            "update_input_attribute"
            | "update_via_let"
            | "update_via_module_argument"
            | "update_chained" => ("r.comment", "1", "comment"),
            "replace_plain" | "replace_via_let" | "replace_in_module" | "replace_cascade"
            | "replace_chained" | "inplace_control" => ("r.identifier", "a-id", "comment"),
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
    fn control(self) -> bool {
        self.name.ends_with("control")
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
        let attribute = match self.name {
            "replace_user_attribute" => "replacement_key",
            "update_nested_field" => "lifecycle_configuration",
            name if name.starts_with("update_") => "comment",
            _ => "identifier",
        };
        let mut reference = json!({"ResourceRef": {"path": {
            "binding": "r", "attribute": attribute
        }}});
        if self.name == "update_nested_field" {
            reference["ResourceRef"]["path"]["segments"] = json!([
                {"kind": "field", "name": "transition"},
                {"kind": "field", "name": "storage_class"}
            ]);
        }
        if self.name == "update_in_interpolation" {
            json!({"Interpolation": [
                {"Literal": "^"}, {"Expr": reference}, {"Literal": "$"}
            ]})
        } else {
            reference
        }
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
        assert_success("carina init", &scenario.carina(&["init", "."]));

        // Measure read addresses before any resource exists. Expected inputs
        // below are authored refs: HEAD folds user attributes even in this plan.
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
            [if case.chained() {
                "c-old-chain"
            } else {
                "c-old"
            }],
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
        scenario.suffix = true;
        scenario.clear_operations();
        scenario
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
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env_remove("CLICOLOR_FORCE")
            .args(args);
        if self.suffix {
            command.env("CARINA_MOCK_IDENTIFIER_SUFFIX", "v2");
        }
        command.output().expect("run carina")
    }

    fn clear_operations(&self) {
        fs::write(&self.operation_log, "").expect("clear mock operation log");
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
            rendered.contains("-/+ mock.test.resource r")
        } else {
            rendered.contains("~ mock.test.resource r")
                && !rendered.contains("-/+ mock.test.resource r")
        },
        format!("{label}: r must have the expected replacement/in-place change:\n{rendered}"),
    );
    let expected_input = if case.control() {
        format!("name_regex: '{}'", case.old_input)
    } else {
        format!("name_regex: {}", case.input)
    };
    checks.check(
        rendered.contains(&expected_input),
        format!("{label}: q must show {expected_input}:\n{rendered}"),
    );
    if case.control() {
        checks.check(
            scenario
                .operations()
                .lines()
                .any(|line| line == "read iam.Roles.q"),
            format!("{label}: unchanged input must keep q's plan-time read"),
        );
    } else {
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
        let expected = case.expected_read_input(identity);
        checks.check(
            actual == Some(&expected),
            format!("{label}: Read {identity} must retain input {expected}; got {actual:?}"),
        );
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
            deleted
                .zip(created)
                .is_some_and(|(delete, create)| delete < create)
                && updated.is_none(),
            format!("{label}: delete r must precede create r:\n{operations}"),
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
            ordered,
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
    let attributes = scenario.resource_attributes();
    let expected_id = if case.replacement() {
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
    } else if case.chained() {
        "c-new-chain"
    } else {
        "c-new"
    };
    let names = scenario.consumer_names();
    checks.check(
        names == [expected_name],
        format!("{label}: c's final name must be {expected_name} from the input-keyed mock; got {names:?}"),
    );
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
        scenario.clear_operations();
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
        "live and saved-plan apply must persist the same resource attributes".to_owned(),
    );
    checks.finish(case);
}

#[test]
fn replace_plain() {
    changed_input_case("replace_plain");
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
    changed_input_case("inplace_control");
}

#[test]
fn replace_user_attribute() {
    changed_input_case("replace_user_attribute");
}

#[test]
fn update_input_attribute() {
    changed_input_case("update_input_attribute");
}

#[test]
fn update_other_attribute_control() {
    changed_input_case("update_other_attribute_control");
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
fn update_chained() {
    changed_input_case("update_chained");
}

#[test]
fn update_in_interpolation() {
    changed_input_case("update_in_interpolation");
}

#[test]
fn update_nested_field() {
    changed_input_case("update_nested_field");
}
