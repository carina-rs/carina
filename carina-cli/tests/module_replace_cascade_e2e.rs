//! Module attribute replacement cascades and replacement-sensitive reads (#4663).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
    operation_log: PathBuf,
    upstream: String,
    initial_identifier: String,
    consumers: BTreeMap<String, String>,
    replacement: bool,
    read: bool,
    suffix: bool,
    hint: &'static str,
    unaffected_name: &'static str,
}

impl Scenario {
    fn applied_fixture(case: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_path_buf();
        copy_fixture(
            &Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/module_replace_cascade")
                .join(case),
            &project,
        );
        let mut scenario = Self {
            mock_state: project.join("mock-provider-state.json"),
            operation_log: project.join("mock-operations.log"),
            project,
            _temp: temp,
            upstream: String::new(),
            initial_identifier: String::new(),
            consumers: BTreeMap::new(),
            replacement: !matches!(case, "G_unrelated" | "I_unrelated_resource"),
            read: case == "B_read",
            suffix: false,
            hint: if case == "H_module_for" {
                "ms.k1.rid"
            } else {
                "m.rid"
            },
            unaffected_name: if case == "I_unrelated_resource" {
                "c-o-id"
            } else {
                "c-fixed"
            },
        };
        // Echo the generated identifier during the initial apply.
        fs::write(
            &scenario.mock_state,
            serde_json::to_vec_pretty(&json!({
                "version": 3, "states": {},
                "data_sources": {"iam.Roles.q": {
                    "names": ["new"],
                    "require_existing_match": true,
                    "names_from_name_regex": true
                }}
            }))
            .unwrap(),
        )
        .unwrap();
        assert_success("init", &scenario.carina(&["init", "."]));
        assert_success(
            "initial apply",
            &scenario.carina(&["apply", "--auto-approve", "--lock=false", "."]),
        );
        let attributes = scenario.attributes();
        scenario.initial_identifier = attributes
            .values()
            .find(|attrs| attrs["replacement_key"].is_string())
            .unwrap()["identifier"]
            .as_str()
            .unwrap()
            .to_owned();
        if scenario.read {
            // Keep the initial lookup distinct from the replacement's result.
            let mut mock: Value =
                serde_json::from_slice(&fs::read(&scenario.mock_state).unwrap()).unwrap();
            let query = &mut mock["data_sources"]["iam.Roles.q"];
            query
                .as_object_mut()
                .unwrap()
                .remove("names_from_name_regex");
            query["names_by_name_regex"] = json!({
                &scenario.initial_identifier: [&scenario.initial_identifier]
            });
            fs::write(
                &scenario.mock_state,
                serde_json::to_vec_pretty(&mock).unwrap(),
            )
            .unwrap();
        }
        for (identity, attributes) in attributes {
            let name = attributes["name"].as_str().unwrap();
            if name == "a" || name.starts_with("a-") {
                assert_eq!(attributes["identifier"], format!("{name}-id"));
                scenario.upstream = identity;
            } else if name != "o" {
                let prefix = if case == "F_for" {
                    assert!(
                        name == format!("x-{}", scenario.initial_identifier)
                            || name == format!("y-{}", scenario.initial_identifier),
                        "{name}"
                    );
                    name.strip_suffix(&scenario.initial_identifier).unwrap()
                } else if scenario.replacement {
                    assert_eq!(name, format!("c-{}", scenario.initial_identifier));
                    "c-"
                } else {
                    assert_eq!(name, scenario.unaffected_name);
                    "c-"
                };
                scenario.consumers.insert(identity, prefix.to_owned());
            }
        }
        assert!(!scenario.upstream.is_empty());
        assert_eq!(
            scenario.consumers.len(),
            if case == "F_for" { 2 } else { 1 }
        );
        fs::copy(
            scenario.project.join("main.crn.v2"),
            scenario.project.join("main.crn"),
        )
        .unwrap();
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
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .args(args);
        if self.suffix {
            command.env("CARINA_MOCK_IDENTIFIER_SUFFIX", "v2");
        }
        command.output().expect("run carina")
    }

    fn attributes(&self) -> BTreeMap<String, Value> {
        let state: Value =
            serde_json::from_slice(&fs::read(self.project.join("carina.state.json")).unwrap())
                .unwrap();
        state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| {
                row["resource_type"] == "test.resource" && row["current"]["kind"] == "applied"
            })
            .map(|row| {
                (
                    row["identity"].as_str().unwrap().to_owned(),
                    row["current"]["attributes"].clone(),
                )
            })
            .collect()
    }

    fn clear_operations(&self) {
        fs::write(&self.operation_log, "").unwrap();
    }
}

fn copy_fixture(source: &Path, destination: &Path) {
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir(&target).unwrap();
            copy_fixture(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_success(label: &str, output: &Output) {
    assert!(output.status.success(), "{label}: {}", output_text(output));
}

#[derive(Default)]
struct Checks(Vec<String>);

impl Checks {
    fn check(&mut self, passed: bool, message: impl Into<String>) {
        if !passed {
            self.0.push(message.into());
        }
    }
}

fn check_plan(checks: &mut Checks, scenario: &Scenario, label: &str, output: &Output) {
    assert_success(label, output);
    let text = output_text(output);
    let hint = if scenario.read {
        "q.names"
    } else if scenario.upstream == "r" {
        "r.identifier"
    } else {
        scenario.hint
    };
    for (consumer, prefix) in &scenario.consumers {
        let replacement = text.contains(&format!("-/+ mock.test.resource {consumer} "));
        checks.check(
            replacement == scenario.replacement,
            format!("{label}: unexpected replacement status for {consumer}:\n{text}"),
        );
        if scenario.replacement {
            let initial_identifier = &scenario.initial_identifier;
            let expected_hint = if scenario.read {
                text.lines().any(|line| {
                    line.contains(&format!("name: '{prefix}{initial_identifier}' →"))
                        && line.contains(hint)
                        && line.contains("forces replacement")
                        && (line.contains("known after apply") || line.contains("q.names[0]"))
                })
            } else {
                text.contains(&format!(
                    "name: '{prefix}{initial_identifier}' → \"{prefix}${{{hint}}}\" (forces replacement, known after apply)"
                ))
            };
            checks.check(
                expected_hint,
                format!("{label}: {consumer} must retain the consumer reference hint:\n{text}"),
            );
        }
    }
    if scenario.replacement {
        checks.check(
            text.contains(&format!("+/- mock.test.resource {} ", scenario.upstream)),
            format!("{label}: upstream must be created before destroy:\n{text}"),
        );
    } else {
        checks.check(
            text.contains(&format!("-/+ mock.test.resource {} ", scenario.upstream))
                && !text.contains(&format!("+/- mock.test.resource {} ", scenario.upstream)),
            format!("{label}: an unrelated output must not promote the upstream to create before destroy:\n{text}"),
        );
    }
    if scenario.read {
        checks.check(
            text.contains("name_regex: m.rid"),
            format!("{label}: deferred read must retain m.rid:\n{text}"),
        );
    }

    let output = scenario.carina(&["plan", "--json", "."]);
    assert_success("JSON plan", &output);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let effects = json["plan"]["effects"].as_array().unwrap();
    for consumer in scenario.consumers.keys() {
        let create = effects
            .iter()
            .any(|effect| effect["Create"]["id"]["identity"] == *consumer);
        let delete = effects
            .iter()
            .any(|effect| effect["Delete"]["id"]["identity"] == *consumer);
        checks.check(
            create == scenario.replacement && delete == scenario.replacement,
            format!("{label}: JSON must contain a replacement pair for {consumer} exactly when its output changes:\n{json:#}"),
        );
    }
    if scenario.read {
        let input = effects.iter().find_map(|effect| {
            effect
                .get("Read")
                .map(|read| &read["resource"]["attributes"]["name_regex"])
        });
        checks.check(
            input == Some(&json!({"ResourceRef": {"path": {"binding": "m", "attribute": "rid"}}})),
            format!("{label}: JSON read must retain m.rid for apply; got {input:?}"),
        );
        checks.check(
            json["data_source_values"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["value"]["kind"] != "read"),
            format!("{label}: q must be deferred to apply:\n{json:#}"),
        );
    }
}

fn check_apply(checks: &mut Checks, scenario: &Scenario, label: &str) {
    let operations = fs::read_to_string(&scenario.operation_log).unwrap();
    let lines: Vec<_> = operations.lines().collect();
    let position = |verb: &str, identity: &str| {
        lines
            .iter()
            .position(|line| *line == format!("{verb} test.resource.{identity}"))
    };
    let create_r = position("create", &scenario.upstream);
    let delete_r = position("delete", &scenario.upstream);
    checks.check(
        create_r.is_some() && delete_r.is_some(),
        format!("{label}: upstream must be replaced:\n{operations}"),
    );
    if !scenario.replacement {
        checks.check(
            delete_r.zip(create_r).is_some_and(|(delete, create)| delete < create),
            format!("{label}: an unrelated output must keep the upstream's destroy-before-create order:\n{operations}"),
        );
    }
    for consumer in scenario.consumers.keys() {
        let delete_c = position("delete", consumer);
        let create_c = position("create", consumer);
        let ordered = create_r
            .zip(delete_c)
            .zip(create_c.zip(delete_r))
            .is_some_and(|((create_r, delete_c), (create_c, delete_r))| {
                create_r < delete_c
                    && delete_c < create_c
                    && delete_c < delete_r
                    // With a deferred read, the old consumer's deletion
                    // releases upstream cleanup. The new consumer uses the
                    // new upstream and can still be awaiting its intent write.
                    && (scenario.read || create_c < delete_r)
            });
        checks.check(
            if scenario.replacement { ordered } else { delete_c.is_none() && create_c.is_none() },
            format!("{label}: replacement must create upstream before replacing {consumer}, and delete the old consumer before upstream cleanup (constant output keeps consumer):\n{operations}"),
        );
        if scenario.read {
            let read = lines.iter().rposition(|line| *line == "read iam.Roles.q");
            checks.check(
                create_r.zip(read).zip(delete_c).is_some_and(|((create, read), delete)| create < read && read < delete),
                format!("{label}: last read must follow the replacement create and precede consumer replacement:\n{operations}"),
            );
        }
    }
    let attributes = scenario.attributes();
    let identifier = attributes[&scenario.upstream]["identifier"]
        .as_str()
        .unwrap();
    checks.check(
        identifier != scenario.initial_identifier,
        format!("{label}: upstream must publish a new identifier; got {identifier}"),
    );
    for (consumer, prefix) in &scenario.consumers {
        let expected = if scenario.read {
            "c-new".to_owned()
        } else if scenario.replacement {
            format!("{prefix}{identifier}")
        } else {
            scenario.unaffected_name.to_owned()
        };
        checks.check(
            attributes
                .get(consumer)
                .is_some_and(|attrs| attrs["name"] == expected),
            format!(
                "{label}: {consumer} must consume {expected}; got {:?}",
                attributes.get(consumer)
            ),
        );
    }
    let second = scenario.carina(&["plan", "."]);
    let second_text = output_text(&second);
    // Read effects remain visible in an otherwise clean plan.
    checks.check(
        second.status.success()
            && (second_text.contains("No changes")
                || (scenario.read
                    && second_text
                        .contains("Plan: 1 to read, 0 to add, 0 to change, 0 to destroy."))),
        format!("{label}: second plan must be clean:\n{second_text}"),
    );
    let second_json = scenario.carina(&["plan", "--json", "."]);
    assert_success("second JSON plan", &second_json);
    let second_json: Value = serde_json::from_slice(&second_json.stdout).unwrap();
    let effects = second_json["plan"]["effects"].as_array().unwrap();
    checks.check(
        effects.iter().all(|effect| effect.get("Read").is_some()),
        format!(
            "{label}: second JSON plan must contain no managed resource effects:\n{second_json:#}"
        ),
    );
    if scenario.read {
        checks.check(
            effects.len() == 1 && effects[0]["Read"]["resource"]["attributes"]["name_regex"] == json!({"String": identifier}),
            format!("{label}: the settled query must use the new identifier {identifier}:\n{second_json:#}"),
        );
    }
}

fn replacement_case(case: &str) {
    // Exercise every boundary even when the first plan assertion fails.
    let mut checks = Checks::default();
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture(case);
        let label = if saved { "saved plan" } else { "live apply" };
        let plan = scenario.carina(if saved {
            &["plan", "--out", "change.plan", "."]
        } else {
            &["plan", "."]
        });
        check_plan(&mut checks, &scenario, label, &plan);
        scenario.clear_operations();
        let apply = scenario.carina(&[
            "apply",
            "--auto-approve",
            "--lock=false",
            if saved { "change.plan" } else { "." },
        ]);
        checks.check(
            apply.status.success(),
            format!("{label}: {}", output_text(&apply)),
        );
        check_apply(&mut checks, &scenario, label);
    }
    assert!(checks.0.is_empty(), "{case}:\n{}", checks.0.join("\n\n"));
}

#[test]
fn module_attribute_replaces_root_consumer() {
    replacement_case("A_module_root");
}

#[test]
fn module_attribute_defers_replacement_sensitive_read() {
    replacement_case("B_read");
}

#[test]
fn module_attribute_through_let_replaces_consumer() {
    replacement_case("C_let");
}

#[test]
fn nested_module_attribute_replaces_consumer() {
    replacement_case("D_nested");
}

#[test]
fn module_attribute_argument_replaces_module_consumer() {
    replacement_case("E_arg");
}

#[test]
fn module_attribute_replaces_each_loop_consumer() {
    replacement_case("F_for");
}

#[test]
fn constant_module_attribute_keeps_consumer() {
    replacement_case("G_unrelated");
}

#[test]
fn direct_reference_replacement_control() {
    replacement_case("Z_direct");
}

#[test]
fn module_called_inside_loop_replaces_consumer_with_indexed_hint() {
    replacement_case("H_module_for");
}

#[test]
fn unrelated_resource_module_output_keeps_consumer_and_destroy_first_order() {
    replacement_case("I_unrelated_resource");
}

#[test]
fn module_attribute_phase2_read_errors_are_held() {
    for saved in [false, true] {
        let scenario = Scenario::applied_fixture("B_read");
        // The new input has no current match until the replacement is created.
        let module = scenario.project.join("mod/main.crn");
        let source = fs::read_to_string(&module).unwrap();
        fs::write(
            &module,
            source.replace("rid = r.identifier", "rid = r.replacement_key"),
        )
        .unwrap();
        let plan = scenario.carina(if saved {
            &["plan", "--out", "change.plan", "."]
        } else {
            &["plan", "."]
        });
        assert_success("module held read-error plan", &plan);
        let rendered = output_text(&plan);
        assert!(rendered.contains("name_regex: m.rid"), "{rendered}");
        assert!(!rendered.to_lowercase().contains("error"), "{rendered}");
        assert!(!rendered.to_lowercase().contains("warning"), "{rendered}");
        let json = scenario.carina(&["plan", "--json", "."]);
        assert_success("module held read-error JSON plan", &json);
        let json: Value = serde_json::from_slice(&json.stdout).unwrap();
        assert!(
            json["plan"]["effects"]
                .as_array()
                .unwrap()
                .iter()
                .any(|effect| {
                    effect["Read"]["resource"]["attributes"]["name_regex"]
                        == json!({"ResourceRef": {"path": {"binding": "m", "attribute": "rid"}}})
                }),
            "{json:#}"
        );
        scenario.clear_operations();
        let apply = scenario.carina(&[
            "apply",
            "--auto-approve",
            "--lock=false",
            if saved { "change.plan" } else { "." },
        ]);
        assert_success("module held read-error apply", &apply);
        assert!(
            scenario
                .attributes()
                .values()
                .any(|attrs| attrs["name"] == "c-new")
        );
        let operations = fs::read_to_string(&scenario.operation_log).unwrap();
        let lines = operations.lines().collect::<Vec<_>>();
        let create = lines
            .iter()
            .position(|line| *line == format!("create test.resource.{}", scenario.upstream))
            .unwrap();
        let read = lines
            .iter()
            .rposition(|line| *line == "read iam.Roles.q")
            .unwrap();
        assert!(create < read, "{operations}");
    }
}

#[test]
fn module_attribute_missing_resource_defers_folded_read() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().to_path_buf();
    copy_fixture(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/module_replace_cascade/B_read"),
        &project,
    );
    let module = project.join("mod/main.crn");
    let source = fs::read_to_string(&module).unwrap();
    fs::write(
        &module,
        source.replace("rid = r.identifier", "rid = r.replacement_key"),
    )
    .unwrap();
    let scenario = Scenario {
        _temp: temp,
        project: project.to_path_buf(),
        mock_state: project.join("mock-provider-state.json"),
        operation_log: project.join("mock-operations.log"),
        upstream: String::new(),
        initial_identifier: String::new(),
        consumers: BTreeMap::new(),
        replacement: false,
        read: true,
        suffix: false,
        hint: "m.rid",
        unaffected_name: "",
    };
    fs::write(&scenario.mock_state, serde_json::to_vec(&json!({
        "version": 3, "states": {}, "data_sources": {"iam.Roles.q": {"names": ["new"], "require_existing_match": true}}
    })).unwrap()).unwrap();
    assert_success("init", &scenario.carina(&["init", "."]));
    let plan = scenario.carina(&["plan", "--json", "."]);
    assert_success("module missing-resource plan", &plan);
    let json: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert!(
        json["data_source_values"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["value"]["kind"] != "read"),
        "{json:#}"
    );
    assert!(
        !fs::read_to_string(&scenario.operation_log)
            .unwrap_or_default()
            .contains("read iam.Roles.q")
    );
}
