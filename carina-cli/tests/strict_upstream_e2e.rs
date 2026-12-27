//! Strict upstream readiness regressions for carina#4567.
//!
//! Missing states and required exports fail before provider I/O or state writes.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    root: PathBuf,
    up: PathBuf,
    down: PathBuf,
    mock_state: PathBuf,
    operation_log: PathBuf,
}

impl Scenario {
    fn from_fixture(case: &str) -> Self {
        let temp = tempfile::tempdir().expect("create temporary projects");
        let root = temp.path().to_path_buf();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/strict_upstream")
            .join(case);
        let scenario = Self {
            up: root.join("up"),
            down: root.join("down"),
            mock_state: root.join("mock-provider-state.json"),
            operation_log: root.join("mock-operations.log"),
            root,
            _temp: temp,
        };

        // Initialize providers before installing the case's main configuration:
        // preservation cases deliberately contain parser/validation errors.
        for project in ["up", "down"] {
            let destination = scenario.root.join(project);
            fs::create_dir(&destination).expect("create project directory");
            for (file, default) in [
                ("providers.crn", "provider mock {}\n"),
                (
                    "backend.crn",
                    "backend local { path = \"carina.state.json\" }\n",
                ),
            ] {
                let contents = file_contents(&fixture.join(project).join(file))
                    .unwrap_or_else(|| default.as_bytes().to_vec());
                fs::write(destination.join(file), contents)
                    .expect("write initialization configuration");
            }
            assert_success(
                "carina init",
                &scenario.carina(&destination, &["init", "."]),
            );
        }
        copy_directory(&fixture, &scenario.root);
        scenario.clear_operation_log();
        scenario
    }

    fn carina(&self, project: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_carina"))
            .current_dir(project)
            .env("NO_COLOR", "1")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .env_remove("CLICOLOR_FORCE")
            .args(args)
            .output()
            .expect("run carina")
    }

    fn clear_operation_log(&self) {
        fs::write(&self.operation_log, "").expect("clear mock operation log");
    }

    fn operations(&self) -> String {
        fs::read_to_string(&self.operation_log).expect("read mock operation log")
    }

    fn publish_upstream(&self) {
        assert_success(
            "apply upstream",
            &self.carina(&self.up, &["apply", "--auto-approve", "--lock=false", "."]),
        );
        assert!(self.up.join("carina.state.json").is_file());
        self.clear_operation_log();
    }

    fn add_unpublished_export(&self, export: &str) {
        self.publish_upstream();
        let state_path = self.up.join("carina.state.json");
        let before = file_contents(&state_path);
        assert!(read_json(&state_path)["exports"].get(export).is_none());
        copy_directory(&self.root.join("up_next"), &self.up);
        assert_eq!(
            file_contents(&state_path),
            before,
            "editing declarations must not apply them"
        );
    }

    fn validate_without_state_io(&self) {
        let up_before = file_contents(&self.up.join("carina.state.json"));
        let down_before = file_contents(&self.down.join("carina.state.json"));
        self.clear_operation_log();
        assert_success("validate", &self.carina(&self.down, &["validate", "."]));
        assert!(
            self.operations().is_empty(),
            "validate must not call a provider"
        );
        assert_eq!(file_contents(&self.up.join("carina.state.json")), up_before);
        assert_eq!(
            file_contents(&self.down.join("carina.state.json")),
            down_before
        );
    }

    fn state(&self) -> Value {
        read_json(&self.down.join("carina.state.json"))
    }

    fn assert_resource_name(&self, expected: &str) {
        let state = self.state();
        let resources: Vec<_> = state["resources"]
            .as_array()
            .expect("state resources")
            .iter()
            .filter(|resource| resource["resource_type"] == "test.resource")
            .collect();
        assert_eq!(resources.len(), 1, "expected one managed resource: {state}");
        assert_eq!(resources[0]["current"]["kind"], "applied");
        assert_eq!(resources[0]["current"]["attributes"]["name"], expected);
    }

    fn apply_both_then_remove_upstream_state(&self) {
        self.publish_upstream();
        self.validate_without_state_io();
        let plan = self.carina(&self.down, &["plan", "."]);
        assert_success("plan with published upstream", &plan);
        assert!(output_text(&plan).contains("name: 'up-name'"));
        assert_success(
            "apply downstream",
            &self.carina(
                &self.down,
                &["apply", "--auto-approve", "--lock=false", "."],
            ),
        );
        self.assert_resource_name("up-name");
        fs::rename(
            self.up.join("carina.state.json"),
            self.up.join("removed.state.json"),
        )
        .expect("remove published upstream state");
        self.clear_operation_log();
    }

    fn reject(
        &self,
        args: &[&str],
        diagnostic: Diagnostic<'_>,
        failures: &mut Vec<String>,
    ) -> Output {
        let before = file_contents(&self.down.join("carina.state.json"));
        let mock_before = file_contents(&self.mock_state);
        self.clear_operation_log();
        let output = self.carina(&self.down, args);
        let rendered = output_text(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let operations = self.operations();
        let mut problems = Vec::new();
        if output.status.success() {
            problems.push("unexpected exit 0".to_string());
        }
        match diagnostic {
            Diagnostic::MissingState => {
                let message = "upstream_state 'up': no state found at ";
                let source_path = self.down.join("../up").display().to_string();
                let canonical_path = self.up.display().to_string();
                if !stderr.contains(message)
                    || !(stderr.contains(&source_path) || stderr.contains(&canonical_path))
                {
                    problems.push("missing the existing missing-state diagnostic and path".into());
                }
            }
            Diagnostic::MissingExport(export) => {
                // Pin the facts, leaving the maintainer free to choose wording.
                let text = stderr.to_lowercase();
                let names_binding = text
                    .split(|character: char| !character.is_alphanumeric() && character != '_')
                    .any(|word| word == "up");
                let absent = [
                    "missing",
                    "absent",
                    "not present",
                    "not found",
                    "not in",
                    "does not contain",
                    "does not have",
                    "has no",
                    "not published",
                    "not saved",
                    "not been saved",
                ]
                .iter()
                .any(|word| text.contains(word));
                if !(names_binding
                    && text.contains(export)
                    && text.contains("export")
                    && text.contains("state")
                    && absent)
                {
                    problems.push(format!("missing a diagnostic that export {export} is absent from binding up's saved state"));
                }
            }
            Diagnostic::Static(message) => {
                if !rendered.contains(message) {
                    problems.push(format!("missing static diagnostic: {message}"));
                }
            }
        }
        if !operations.is_empty() {
            problems.push(format!("provider operations ran: {}", operations.trim()));
        }
        // In particular, D04b/D04c must stop before querying mock.iam.Roles.
        if operations.lines().any(|line| line.starts_with("read ")) {
            problems.push("a provider read ran before rejection".into());
        }
        if file_contents(&self.down.join("carina.state.json")) != before {
            problems.push("downstream state was written or changed".into());
        }
        if file_contents(&self.mock_state) != mock_before {
            problems.push("mock provider state changed".into());
        }
        if args.contains(&"--json") && serde_json::from_slice::<Value>(&output.stdout).is_ok() {
            problems.push("printed a JSON plan before rejection".into());
        }
        for forbidden in [
            "Execution Plan:",
            "Plan:",
            "Refreshing state",
            "Applying changes",
            "Saving state",
            "State saved",
            "Apply complete!",
            "known after upstream apply",
            "N records after",
            "Cannot save plan:",
            "-/+",
            "must be replaced",
            "forces replacement",
        ] {
            if rendered.contains(forbidden) {
                problems.push(format!("printed {forbidden:?} before rejection"));
            }
        }
        if !problems.is_empty() {
            failures.push(format!(
                "carina {}: {}\n{rendered}",
                args.join(" "),
                problems.join("; ")
            ));
        }
        output
    }

    fn reject_plan_and_apply(&self, diagnostic: Diagnostic<'_>, failures: &mut Vec<String>) {
        self.reject(&["plan", "."], diagnostic, failures);
        self.reject(
            &["apply", "--auto-approve", "--lock=false", "."],
            diagnostic,
            failures,
        );
    }
}

#[derive(Clone, Copy)]
enum Diagnostic<'a> {
    MissingState,
    MissingExport(&'a str),
    Static(&'a str),
}

fn copy_directory(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create fixture destination");
    for entry in fs::read_dir(source).expect("read fixture directory") {
        let entry = entry.expect("read fixture entry");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("fixture file type").is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy fixture file");
        }
    }
}

fn file_contents(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => panic!("read {}: {error}", path.display()),
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON state")).expect("parse JSON state")
}

fn output_text(output: &Output) -> String {
    format!(
        "{}\n{}",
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

fn finish(failures: Vec<String>) {
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

fn missing_state_case(case: &str) {
    let scenario = Scenario::from_fixture(case);
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingState, &mut failures);
    finish(failures);
}

fn static_rejection(scenario: &Scenario, message: &str, failures: &mut Vec<String>) {
    let diagnostic = Diagnostic::Static(message);
    scenario.reject(&["validate", "."], diagnostic, failures);
    scenario.reject_plan_and_apply(diagnostic, failures);
}

fn coalesced_success(case: &str, expected: &str, missing_export: bool) {
    let scenario = Scenario::from_fixture(case);
    if missing_export {
        scenario.add_unpublished_export("extra");
    } else {
        scenario.publish_upstream();
    }
    scenario.validate_without_state_io();
    let before = file_contents(&scenario.down.join("carina.state.json"));
    let plan = scenario.carina(&scenario.down, &["plan", "."]);
    assert_success("coalesced plan", &plan);
    let rendered = output_text(&plan);
    assert!(
        rendered.contains(&format!("name: '{expected}'")),
        "{rendered}"
    );
    assert!(
        !rendered.contains("known after upstream apply"),
        "{rendered}"
    );
    assert_eq!(
        file_contents(&scenario.down.join("carina.state.json")),
        before
    );
    scenario.clear_operation_log();
    let apply = scenario.carina(
        &scenario.down,
        &["apply", "--auto-approve", "--lock=false", "."],
    );
    assert_success("coalesced apply", &apply);
    assert!(output_text(&apply).contains(&format!("name: '{expected}'")));
    scenario.assert_resource_name(expected);
}

#[test]
fn u01_missing_state() {
    missing_state_case("u01");
}

#[test]
fn u02_missing_export_does_not_create_sibling() {
    let scenario = Scenario::from_fixture("u02");
    scenario.add_unpublished_export("extra");
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("extra"), &mut failures);
    if let Some(contents) = file_contents(&scenario.mock_state) {
        let state: Value = serde_json::from_slice(&contents).expect("parse mock state");
        if state["states"]
            .as_object()
            .expect("mock states")
            .values()
            .any(|attributes| attributes["name"] == "sibling")
        {
            failures.push("the otherwise-valid sibling resource was created".into());
        }
    }
    finish(failures);
}

fn missing_export_in_required_expression(expression: &str) {
    let scenario = Scenario::from_fixture("u02");
    scenario.add_unpublished_export("extra");
    fs::write(
        scenario.down.join("main.crn"),
        format!("{expression}\nlet unrelated = read mock.iam.Roles {{ name_regex = 'x' }}\n"),
    )
    .unwrap();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("extra"), &mut failures);
    finish(failures);
}

#[test]
fn missing_export_stops_before_refreshing_an_existing_sibling() {
    let scenario = Scenario::from_fixture("u02");
    scenario.add_unpublished_export("extra");
    let main = scenario.down.join("main.crn");
    let required = fs::read(&main).unwrap();
    fs::write(
        &main,
        "let up = upstream_state { source = '../up' }\nmock.test.resource { name = 'sibling' }\n",
    )
    .unwrap();
    assert_success(
        "apply existing sibling",
        &scenario.carina(
            &scenario.down,
            &["apply", "--auto-approve", "--lock=false", "."],
        ),
    );
    fs::write(&main, required).unwrap();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("extra"), &mut failures);
    finish(failures);
}

#[test]
fn missing_export_output_modes_stop_before_writing_a_plan() {
    let scenario = Scenario::from_fixture("u02");
    scenario.add_unpublished_export("extra");
    let mut failures = Vec::new();
    for args in [
        vec!["plan", "--out", "plan.json", "."],
        vec!["plan", "--json", "."],
    ] {
        scenario.reject(&args, Diagnostic::MissingExport("extra"), &mut failures);
        assert!(!scenario.down.join("plan.json").exists());
    }
    finish(failures);
}

#[test]
fn missing_export_in_interpolation_stops_before_execution() {
    missing_export_in_required_expression(
        r#"
let up = upstream_state { source = "../up" }
mock.test.resource { name = "sibling" }
mock.test.resource { name = "${up.extra}-suffix" }
"#,
    );
}

#[test]
fn missing_export_in_deferred_for_body_stops_before_unrelated_read() {
    let scenario = Scenario::from_fixture("u02");
    fs::write(
        scenario.up.join("exports.crn"),
        "exports { name: String = upstream_name\nnames: list(String) = ['one', 'two'] }\n",
    )
    .unwrap();
    fs::write(
        scenario.root.join("up_next/exports.crn"),
        "exports { name: String = upstream_name\nnames: list(String) = ['one', 'two']\nextra: String = 'e' }\n",
    )
    .unwrap();
    scenario.add_unpublished_export("extra");
    fs::write(
        scenario.down.join("main.crn"),
        r#"
let up = upstream_state { source = "../up" }
for n in up.names {
  mock.test.resource { name = "${n}-${up.extra}" }
}
let unrelated = read mock.iam.Roles { name_regex = "x" }
"#,
    )
    .unwrap();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("extra"), &mut failures);
    finish(failures);
}

#[test]
fn missing_export_in_pending_deferred_for_body_stops_at_load() {
    let scenario = Scenario::from_fixture("pending_for_missing_export");
    scenario.add_unpublished_export("extra");
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("extra"), &mut failures);
    finish(failures);
}

#[test]
fn published_export_in_pending_deferred_for_body_plans_and_applies() {
    pending_deferred_for_export_control("pending_for_published_export", "up-name");
}

#[test]
fn coalesced_export_in_pending_deferred_for_body_uses_default() {
    pending_deferred_for_export_control("pending_for_coalesced_export", "d");
}

fn pending_deferred_for_export_control(case: &str, suffix: &str) {
    let scenario = Scenario::from_fixture(case);
    scenario.add_unpublished_export("extra");
    scenario.validate_without_state_io();
    let plan = scenario.carina(&scenario.down, &["plan", "."]);
    assert_success("plan pending loop with upstream export", &plan);
    assert!(output_text(&plan).contains("known after src applies"));
    assert!(scenario.operations().is_empty());
    assert!(!scenario.down.join("carina.state.json").exists());
    assert_success(
        "apply pending loop with upstream export",
        &scenario.carina(
            &scenario.down,
            &["apply", "--auto-approve", "--lock=false", "."],
        ),
    );
    let state = scenario.state();
    let resources = state["resources"].as_array().expect("saved resources");
    assert_eq!(resources.len(), 4, "{state}");
    let other = resources
        .iter()
        .find(|resource| resource["current"]["attributes"]["name"] == "other")
        .expect("applied other resource");
    let identifier = other["current"]["attributes"]["identifier"]
        .as_str()
        .expect("computed identifier");
    let expected = format!("{identifier}-{suffix}");
    assert!(
        resources
            .iter()
            .any(|resource| resource["current"]["attributes"]["name"] == expected),
        "loop child must resolve the managed identifier and upstream/default value: {state}",
    );
}

#[test]
fn unused_top_level_let_missing_export_plans_and_applies() {
    unconsumed_missing_export_control("unused_missing_export", "sibling");
}

#[test]
fn unused_module_argument_missing_export_plans_and_applies() {
    unconsumed_missing_export_control("unused_module_argument", "unused-argument");
}

#[test]
fn uncalled_function_missing_export_plans_and_applies() {
    unconsumed_missing_export_control("uncalled_function", "ok");
}

#[test]
fn function_unused_local_missing_export_plans_and_applies() {
    unconsumed_missing_export_control("function_unused_local", "ok");
}

#[test]
fn function_overridden_default_missing_export_plans_and_applies() {
    unconsumed_missing_export_control("function_overridden_default", "given");
}

#[test]
fn function_consumed_body_missing_export_stops_at_load() {
    consumed_missing_export_case("function_consumed_body", "extra");
}

#[test]
fn function_consumed_default_missing_export_stops_at_load() {
    consumed_missing_export_case("function_consumed_default", "extra");
}

#[test]
fn function_consumed_local_missing_export_stops_at_load() {
    consumed_missing_export_case("function_consumed_local", "extra");
}

#[test]
fn function_in_pending_for_body_missing_export_stops_at_load() {
    consumed_missing_export_case("function_pending_for_body", "extra");
}

#[test]
fn function_pass_through_missing_export_coalesce_plans_and_applies() {
    reviewed_success("function_pass_through_coalesce", &["d"]);
}

#[test]
fn function_wrapped_missing_export_coalesce_stops_at_load() {
    reviewed_consumed_shape("function_wrapped_coalesce", "extra");
}

fn unconsumed_missing_export_control(case: &str, expected: &str) {
    let scenario = Scenario::from_fixture(case);
    scenario.add_unpublished_export("extra");
    scenario.validate_without_state_io();
    let plan = scenario.carina(&scenario.down, &["plan", "."]);
    assert_success("plan with unconsumed missing export", &plan);
    assert_eq!(plan.status.code(), Some(0));
    assert!(output_text(&plan).contains(&format!("name: '{expected}'")));
    assert!(scenario.operations().is_empty());
    assert!(!scenario.down.join("carina.state.json").exists());
    let apply = scenario.carina(
        &scenario.down,
        &["apply", "--auto-approve", "--lock=false", "."],
    );
    assert_success("apply with unconsumed missing export", &apply);
    assert_eq!(apply.status.code(), Some(0));
    assert!(scenario.operations().contains("create test.resource."));
    assert!(scenario.down.join("carina.state.json").is_file());
    scenario.assert_resource_name(expected);
}

#[test]
fn published_import_interpolation_preserves_the_full_identifier() {
    let scenario = Scenario::from_fixture("published_import_interpolation");
    scenario.publish_upstream();
    let plan = scenario.carina(&scenario.down, &["plan", "."]);
    assert_success("plan published upstream import", &plan);
    let rendered = output_text(&plan);
    assert!(rendered.contains("up-name|literal|literal"), "{rendered}");
    assert!(!rendered.contains("${up.x}"), "{rendered}");
    assert!(scenario.operations().is_empty());
    assert!(!scenario.down.join("carina.state.json").exists());
}

#[test]
fn missing_export_in_module_argument_stops_before_execution() {
    consumed_missing_export_case("consumed_module_argument", "extra");
}

#[test]
fn missing_export_in_module_argument_validation_stops_before_refresh() {
    module_argument_constraint_missing_export("module_argument_validation");
}

#[test]
fn missing_export_in_module_argument_require_stops_before_refresh() {
    module_argument_constraint_missing_export("module_argument_require");
}

#[test]
fn published_export_in_module_argument_validation_plans_and_applies() {
    module_argument_constraint_published_export("module_argument_validation");
}

#[test]
fn published_export_in_module_argument_require_plans_and_applies() {
    module_argument_constraint_published_export("module_argument_require");
}

fn module_argument_constraint_scenario(case: &str, export: &str) -> Scenario {
    let scenario = Scenario::from_fixture(case);
    scenario.add_unpublished_export("extra");
    let main = scenario.down.join("main.crn");
    let constrained = fs::read_to_string(&main).unwrap();
    fs::write(&main, "mock.test.resource { name = 'sibling' }\n").unwrap();
    assert_success(
        "apply existing sibling",
        &scenario.carina(
            &scenario.down,
            &["apply", "--auto-approve", "--lock=false", "."],
        ),
    );
    scenario.assert_resource_name("sibling");
    fs::write(
        &main,
        constrained.replace("up.extra", &format!("up.{export}")),
    )
    .unwrap();
    scenario.validate_without_state_io();
    scenario
}

fn module_argument_constraint_missing_export(case: &str) {
    let scenario = module_argument_constraint_scenario(case, "extra");
    let mut failures = Vec::new();
    for args in [
        vec!["plan", "."],
        vec!["apply", "--auto-approve", "--lock=false", "."],
    ] {
        let output = scenario.reject(&args, Diagnostic::MissingExport("extra"), &mut failures);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.contains("main.crn:4:9: upstream_state 'up': export 'extra'")
            || [
                ": bad",
                "(got ",
                "could not resolve argument",
                "argument 'n'",
            ]
            .iter()
            .any(|message| stderr.contains(message))
        {
            failures.push(format!(
                "carina {} must report the missing export at its reference without a constraint failure:\n{stderr}",
                args.join(" "),
            ));
        }
    }
    finish(failures);
}

fn module_argument_constraint_published_export(case: &str) {
    let scenario = module_argument_constraint_scenario(case, "name");
    let state_before = file_contents(&scenario.down.join("carina.state.json"));
    let mock_before = file_contents(&scenario.mock_state);
    let plan = scenario.carina(&scenario.down, &["plan", "."]);
    assert_success("plan with published constraint input", &plan);
    assert!(output_text(&plan).contains("name: 'child'"));
    assert!(scenario.operations().contains("read test.resource."));
    assert_eq!(
        file_contents(&scenario.down.join("carina.state.json")),
        state_before
    );
    assert_eq!(file_contents(&scenario.mock_state), mock_before);
    scenario.clear_operation_log();
    assert_success(
        "apply with published constraint input",
        &scenario.carina(
            &scenario.down,
            &["apply", "--auto-approve", "--lock=false", "."],
        ),
    );
    let operations = scenario.operations();
    assert!(operations.contains("read test.resource."), "{operations}");
    assert!(operations.contains("create test.resource."), "{operations}");
    let state = scenario.state();
    let mut names = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| {
            assert_eq!(resource["current"]["kind"], "applied");
            resource["current"]["attributes"]["name"].as_str().unwrap()
        })
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(names, ["child", "sibling"]);

    // A present export still runs the constraint and preserves the user's message.
    let module = scenario.down.join("mod/main.crn");
    let constraint = fs::read_to_string(&module).unwrap();
    assert!(constraint.contains("n != \"bad\""));
    fs::write(
        &module,
        constraint.replace("n != \"bad\"", "n != \"up-name\""),
    )
    .unwrap();
    let message = match case {
        "module_argument_validation" => "argument 'n': bad (got 'up-name')",
        "module_argument_require" => "arguments 'n': bad (got n = 'up-name')",
        _ => panic!("unknown constraint fixture: {case}"),
    };
    let state_before = file_contents(&scenario.down.join("carina.state.json"));
    let mock_before = file_contents(&scenario.mock_state);
    for args in [
        vec!["plan", "."],
        vec!["apply", "--auto-approve", "--lock=false", "."],
    ] {
        let output = scenario.carina(&scenario.down, &args);
        let rendered = output_text(&output);
        assert!(!output.status.success(), "{rendered}");
        assert!(rendered.contains(message), "{rendered}");
        assert_eq!(
            file_contents(&scenario.down.join("carina.state.json")),
            state_before
        );
        assert_eq!(file_contents(&scenario.mock_state), mock_before);
    }
}

#[test]
fn missing_export_in_forwarded_module_argument_stops_before_execution() {
    consumed_missing_export_case("forwarded_module_argument", "extra");
}

#[test]
fn missing_export_in_module_argument_attribute_stops_before_execution() {
    consumed_missing_export_case("module_argument_attribute", "extra");
}

#[test]
fn missing_export_in_module_argument_reexport_stops_before_execution() {
    consumed_missing_export_case("module_argument_reexport", "extra");
}

#[test]
fn missing_export_in_let_resource_attribute_stops_before_execution() {
    consumed_missing_export_case("let_resource_attribute", "extra");
}

#[test]
fn missing_export_in_let_interpolation_stops_before_execution() {
    consumed_missing_export_case("let_interpolation", "extra");
}

#[test]
fn missing_export_in_let_for_iterable_stops_before_execution() {
    consumed_missing_export_case("let_for_iterable", "extras");
}

#[test]
fn missing_export_in_let_reexport_stops_before_execution() {
    consumed_missing_export_case("let_reexport", "extra");
}

#[test]
fn missing_export_in_let_chain_stops_before_execution() {
    consumed_missing_export_case("let_chain", "extra");
}

#[test]
fn missing_export_in_coalesced_function_stops_before_execution() {
    consumed_missing_export_case("coalesced_function_missing_export", "extra");
}

fn consumed_missing_export_case(case: &str, export: &str) {
    let scenario = Scenario::from_fixture(case);
    scenario.add_unpublished_export(export);
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport(export), &mut failures);
    finish(failures);
}

#[test]
fn missing_export_in_reexport_stops_before_execution() {
    missing_export_in_required_expression(
        r#"
let up = upstream_state { source = "../up" }
mock.test.resource { name = "sibling" }
exports { again: String = up.extra }
"#,
    );
}

#[test]
fn missing_export_in_default_tags_stops_before_execution() {
    let scenario = Scenario::from_fixture("u02");
    scenario.add_unpublished_export("extra");
    fs::write(
        scenario.down.join("main.crn"),
        "let up = upstream_state { source = '../up' }\nmock.test.resource { name = 'sibling' }\n",
    )
    .unwrap();
    fs::write(
        scenario.down.join("providers.crn"),
        "provider mock { default_tags = { Key = up.extra } }\n",
    )
    .unwrap();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("extra"), &mut failures);
    finish(failures);
}

fn initialize_wasm_mock_provider(scenario: &Scenario) -> String {
    let wasm = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("target/wasm32-wasip2/debug/carina-provider-mock.wasm");
    assert!(wasm.is_file(), "build the mock WASM fixture first");
    let source = format!("file://{}", wasm.display());
    fs::write(
        scenario.down.join("providers.crn"),
        format!("provider mock {{ source = '{source}' }}\n"),
    )
    .unwrap();
    assert_success(
        "initialize WASM provider",
        &scenario.carina(&scenario.down, &["init", ".", "--accept-egress", &source]),
    );
    source
}

#[test]
fn missing_export_in_provider_attribute_stops_before_execution() {
    let scenario = Scenario::from_fixture("u02");
    scenario.add_unpublished_export("extra");
    fs::write(
        scenario.down.join("main.crn"),
        "let up = upstream_state { source = '../up' }\nlet sibling = mock.test.read_back { present = 'sibling' }\n",
    )
    .unwrap();
    let source = initialize_wasm_mock_provider(&scenario);
    fs::write(
        scenario.down.join("providers.crn"),
        format!("provider mock {{ source = '{source}' reference_table = up.extra }}\n"),
    )
    .unwrap();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("extra"), &mut failures);
    finish(failures);
}

fn applied_provider_upstream_scenario() -> Scenario {
    let scenario = Scenario::from_fixture("u02");
    fs::write(
        scenario.up.join("exports.crn"),
        "exports { name: String = upstream_name\nextra: String = '{}' }\n",
    )
    .unwrap();
    scenario.publish_upstream();
    fs::write(
        scenario.down.join("main.crn"),
        "let up = upstream_state { source = '../up' }\nlet sibling = mock.test.read_back { present = 'sibling' }\n",
    )
    .unwrap();
    let source = initialize_wasm_mock_provider(&scenario);
    fs::write(
        scenario.down.join("providers.crn"),
        format!("provider mock {{ source = '{source}' reference_table = up.extra }}\n"),
    )
    .unwrap();
    // Refresh and provider construction consume the same upstream binding.
    fs::write(
        scenario.down.join("exports.crn"),
        "exports { x = up.extra }\n",
    )
    .unwrap();
    assert_success(
        "apply downstream with provider-referenced upstream",
        &scenario.carina(
            &scenario.down,
            &["apply", "--auto-approve", "--lock=false", "."],
        ),
    );
    assert_eq!(
        scenario.state()["exports"],
        serde_json::json!({ "x": "{}" })
    );
    scenario
}

#[test]
fn state_refresh_missing_state_in_provider_attribute_stops_before_execution() {
    let scenario = applied_provider_upstream_scenario();
    fs::rename(
        scenario.up.join("carina.state.json"),
        scenario.up.join("removed.state.json"),
    )
    .expect("remove provider-referenced upstream state");
    scenario.validate_without_state_io();

    let mut failures = Vec::new();
    let output = scenario.reject(
        &["state", "refresh"],
        Diagnostic::MissingState,
        &mut failures,
    );
    let rendered = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{rendered}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("required by provider 'mock' attribute 'reference_table'"),
        "{rendered}"
    );
    finish(failures);
}

#[test]
fn state_refresh_missing_export_in_provider_attribute_stops_before_execution() {
    let scenario = applied_provider_upstream_scenario();
    let state_path = scenario.up.join("carina.state.json");
    let mut state = read_json(&state_path);
    assert!(
        state["exports"]
            .as_object_mut()
            .unwrap()
            .remove("extra")
            .is_some()
    );
    fs::write(&state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    scenario.validate_without_state_io();

    let mut failures = Vec::new();
    let output = scenario.reject(
        &["state", "refresh"],
        Diagnostic::Static(
            "upstream_state 'up': referenced exports are not in the upstream's saved state; apply the upstream first; required by provider 'mock' attribute 'reference_table'",
        ),
        &mut failures,
    );
    assert_eq!(output.status.code(), Some(1), "{}", output_text(&output));
    finish(failures);
}

#[test]
fn missing_export_in_import_id_stops_before_execution() {
    for id in ["\"${up.extra}\"", "\"${up.extra}|suffix\""] {
        missing_export_in_required_expression(&format!(
            "let up = upstream_state {{ source = '../up' }}\nmock.test.resource {{ name = 'sibling' }}\nlet imported = mock.test.resource {{ name = 'imported' }}\nimport {{ to = mock.test.resource 'imported'\nid = {id} }}\n"
        ));
    }
}

#[test]
fn u03a_aliased_bare_upstream_stays_rejected() {
    let scenario = Scenario::from_fixture("u03a");
    let mut failures = Vec::new();
    static_rejection(
        &scenario,
        "'all' is an upstream state, not a value",
        &mut failures,
    );
    finish(failures);
}

#[test]
fn u03b_direct_bare_upstream_stays_rejected() {
    let scenario = Scenario::from_fixture("u03b");
    let mut failures = Vec::new();
    static_rejection(
        &scenario,
        "'up' is an upstream state, not a value",
        &mut failures,
    );
    finish(failures);
}

#[test]
fn u04_missing_state_in_module_argument() {
    missing_state_case("u04");
}

#[test]
fn u05_missing_state_in_for_iterable() {
    missing_state_case("u05");
}

#[test]
fn u06_runtime_if_stays_rejected_with_and_without_state() {
    let scenario = Scenario::from_fixture("u06");
    let message =
        "if condition depends on a runtime value; condition must be statically known at parse time";
    let mut failures = Vec::new();
    static_rejection(&scenario, message, &mut failures);
    scenario.publish_upstream();
    static_rejection(&scenario, message, &mut failures);
    finish(failures);
}

#[test]
fn u07_missing_state_under_coalesce() {
    missing_state_case("u07");
}

#[test]
fn u07b_missing_export_uses_default() {
    coalesced_success("u07b", "d", true);
}

#[test]
fn u07c_present_export_uses_saved_value() {
    coalesced_success("u07c", "up-name", false);
}

#[test]
fn u08_missing_state_in_interpolation() {
    missing_state_case("u08");
}

#[test]
fn u09_missing_state_in_reexport() {
    missing_state_case("u09");
}

#[test]
fn u10_out_and_json_fail_at_load_without_plan_artifact() {
    let scenario = Scenario::from_fixture("u10");
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    for args in [
        vec!["plan", "--out", "plan.json", "."],
        vec!["plan", "--json", "."],
    ] {
        scenario.reject(&args, Diagnostic::MissingState, &mut failures);
        if scenario.down.join("plan.json").exists() {
            failures.push(format!("carina {} wrote a plan file", args.join(" ")));
        }
    }
    finish(failures);
}

#[test]
fn u11_disappeared_state_does_not_plan_replacement() {
    let scenario = Scenario::from_fixture("u11");
    scenario.apply_both_then_remove_upstream_state();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingState, &mut failures);
    finish(failures);
}

#[test]
fn u11_refresh_and_destroy_still_work_without_upstream_state() {
    let scenario = Scenario::from_fixture("u11");
    scenario.apply_both_then_remove_upstream_state();
    let resources_before = scenario.state()["resources"].clone();
    let refresh = scenario.carina(&scenario.down, &["state", "refresh", "--lock=false", "."]);
    assert_success("state refresh without upstream state", &refresh);
    assert!(scenario.operations().contains("read test.resource."));
    assert_eq!(scenario.state()["resources"], resources_before);
    scenario.assert_resource_name("up-name");
    assert!(!scenario.up.join("carina.state.json").exists());

    scenario.clear_operation_log();
    let destroy = scenario.carina(
        &scenario.down,
        &["destroy", "--auto-approve", "--lock=false", "."],
    );
    assert_success("destroy without upstream state", &destroy);
    assert!(scenario.operations().contains("delete test.resource."));
    if scenario.down.join("carina.state.json").exists() {
        assert!(
            scenario.state()["resources"]
                .as_array()
                .expect("resources after destroy")
                .is_empty()
        );
    }
    assert!(!scenario.up.join("carina.state.json").exists());
}

#[test]
fn u12_upstream_inside_module_stays_rejected() {
    let scenario = Scenario::from_fixture("u12");
    let mut failures = Vec::new();
    static_rejection(
        &scenario,
        "upstream_state declarations are not allowed inside modules",
        &mut failures,
    );
    finish(failures);
}

#[test]
fn u13_missing_export_in_for_iterable() {
    let scenario = Scenario::from_fixture("u13");
    scenario.add_unpublished_export("names");
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("names"), &mut failures);
    finish(failures);
}

#[test]
fn missing_export_in_for_iterable_stops_before_unrelated_read() {
    let scenario = Scenario::from_fixture("u13");
    scenario.add_unpublished_export("names");
    let main = scenario.down.join("main.crn");
    let expression = fs::read_to_string(&main).unwrap();
    fs::write(
        &main,
        format!("{expression}\nlet unrelated = read mock.iam.Roles {{ name_regex = 'x' }}\n"),
    )
    .unwrap();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("names"), &mut failures);
    finish(failures);
}

#[test]
fn u14_undeclared_export_stays_rejected() {
    let scenario = Scenario::from_fixture("u14");
    scenario.publish_upstream();
    let mut failures = Vec::new();
    static_rejection(
        &scenario,
        "upstream_state `up` does not export `nope`",
        &mut failures,
    );
    finish(failures);
}

#[test]
fn d04a_present_export_resolves_read_input() {
    let scenario = Scenario::from_fixture("d04a");
    scenario.publish_upstream();
    scenario.validate_without_state_io();
    let before = file_contents(&scenario.down.join("carina.state.json"));
    let plan = scenario.carina(&scenario.down, &["plan", "."]);
    assert_success("plan with upstream read input", &plan);
    let rendered = output_text(&plan);
    assert!(rendered.contains("name_regex: 'x'"), "{rendered}");
    assert!(rendered.contains("name: 'c-n1'"), "{rendered}");
    assert!(scenario.operations().contains("read iam.Roles.q"));
    assert_eq!(
        file_contents(&scenario.down.join("carina.state.json")),
        before
    );

    scenario.clear_operation_log();
    let apply = scenario.carina(
        &scenario.down,
        &["apply", "--auto-approve", "--lock=false", "."],
    );
    assert_success("apply with upstream read input", &apply);
    assert!(scenario.operations().contains("read iam.Roles.q"));
    // Read nodes are transient; the resolved query result reaches saved state
    // through the managed consumer's name.
    scenario.assert_resource_name("c-n1");
}

#[test]
fn d04b_missing_state_stops_before_read() {
    missing_state_case("d04b");
}

#[test]
fn d04c_missing_export_stops_before_read() {
    let scenario = Scenario::from_fixture("d04c");
    scenario.add_unpublished_export("rx");
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport("rx"), &mut failures);
    finish(failures);
}

fn pending_legacy_data_source_cleanup_scenario() -> Scenario {
    let scenario = Scenario::from_fixture("d04a");
    scenario.publish_upstream();
    assert_success(
        "apply downstream before seeding legacy data-source state",
        &scenario.carina(&scenario.down, &["apply", "--auto-approve", "."]),
    );
    scenario.assert_resource_name("c-n1");

    let mut state = scenario.state();
    let resources = state["resources"].as_array_mut().expect("state resources");
    assert_eq!(resources.len(), 1, "data-source reads must be transient");
    // Pre-#3181 state could retain identifier-less read results alongside
    // managed resources. The typed `read` address identifies this cleanup row.
    resources.push(serde_json::json!({
        "resource_type": "iam.Roles",
        "provider": "mock",
        "binding": "q",
        "identity": "q",
        "current": {
            "kind": "missing_identifier",
            "attributes": { "name_regex": "x", "names": ["n1"] },
            "nested_write_only": {}
        }
    }));
    fs::write(
        scenario.down.join("carina.state.json"),
        serde_json::to_vec_pretty(&state).expect("encode legacy data-source state"),
    )
    .expect("seed pending legacy data-source cleanup");
    scenario.clear_operation_log();
    scenario
}

#[test]
fn missing_upstream_state_preserves_pending_legacy_data_source_cleanup() {
    let mut failures = Vec::new();
    for lock in ["--lock=true", "--lock=false"] {
        let scenario = pending_legacy_data_source_cleanup_scenario();
        fs::rename(
            scenario.up.join("carina.state.json"),
            scenario.up.join("removed.state.json"),
        )
        .expect("remove upstream state before apply with pending cleanup");
        scenario.reject(
            &["apply", "--auto-approve", lock, "."],
            Diagnostic::MissingState,
            &mut failures,
        );
    }
    finish(failures);
}

#[test]
fn missing_upstream_export_preserves_pending_legacy_data_source_cleanup() {
    let mut failures = Vec::new();
    for lock in ["--lock=true", "--lock=false"] {
        let scenario = pending_legacy_data_source_cleanup_scenario();
        let upstream_path = scenario.up.join("carina.state.json");
        let mut upstream = read_json(&upstream_path);
        assert!(
            upstream["exports"]
                .as_object_mut()
                .unwrap()
                .remove("rx")
                .is_some()
        );
        fs::write(
            &upstream_path,
            serde_json::to_vec_pretty(&upstream).expect("encode upstream with missing export"),
        )
        .expect("remove consumed upstream export before apply with pending cleanup");
        scenario.reject(
            &["apply", "--auto-approve", lock, "."],
            Diagnostic::MissingExport("rx"),
            &mut failures,
        );
    }
    finish(failures);
}

#[test]
fn published_upstream_allows_pending_legacy_data_source_cleanup() {
    for lock in ["--lock=true", "--lock=false"] {
        let scenario = pending_legacy_data_source_cleanup_scenario();
        let serial_before = scenario.state()["serial"].as_u64().expect("state serial");
        assert_success(
            "apply with published upstream and pending legacy data-source cleanup",
            &scenario.carina(&scenario.down, &["apply", "--auto-approve", lock, "."]),
        );
        let state = scenario.state();
        assert!(state["serial"].as_u64().unwrap() > serial_before);
        assert_eq!(state["resources"].as_array().unwrap().len(), 1);
        scenario.assert_resource_name("c-n1");
        let operations = scenario.operations();
        assert!(operations.contains("read iam.Roles.q"), "{operations}");
        assert!(operations.contains("read test.resource."), "{operations}");
        assert!(!operations.contains("create "), "{operations}");
        assert!(!operations.contains("delete "), "{operations}");
    }
}

// Review rounds 1-4: each consumed shape also has a saved sibling to refresh.
fn reviewed_consumed_shape(case: &str, export: &str) {
    let scenario = Scenario::from_fixture(case);
    scenario.add_unpublished_export(export);
    let main = scenario.down.join("main.crn");
    let required = fs::read(&main).unwrap();
    fs::write(&main, "mock.test.resource { name = 'sibling' }\n").unwrap();
    assert_success(
        &format!("{case}: apply existing sibling"),
        &scenario.carina(
            &scenario.down,
            &["apply", "--auto-approve", "--lock=false", "."],
        ),
    );
    scenario.assert_resource_name("sibling");
    fs::write(&main, required).unwrap();
    scenario.validate_without_state_io();
    let mut failures = Vec::new();
    scenario.reject_plan_and_apply(Diagnostic::MissingExport(export), &mut failures);
    assert!(failures.is_empty(), "{case}: {}", failures.join("\n\n"));
}

fn reviewed_success(case: &str, expected_names: &[&str]) -> Scenario {
    let scenario = Scenario::from_fixture(case);
    scenario.add_unpublished_export("extra");
    scenario.validate_without_state_io();
    let up_before = file_contents(&scenario.up.join("carina.state.json"));
    let down_before = file_contents(&scenario.down.join("carina.state.json"));
    let plan = scenario.carina(&scenario.down, &["plan", "."]);
    assert_success(&format!("{case}: plan"), &plan);
    assert_eq!(plan.status.code(), Some(0));
    let rendered = output_text(&plan);
    for name in expected_names {
        assert!(
            rendered.contains(&format!("name: '{name}'")),
            "{case}: {rendered}"
        );
    }
    assert!(
        !rendered.contains("known after upstream apply"),
        "{case}: {rendered}"
    );
    assert!(
        scenario.operations().is_empty(),
        "{case}: {}",
        scenario.operations()
    );
    assert_eq!(
        file_contents(&scenario.down.join("carina.state.json")),
        down_before
    );
    let apply = scenario.carina(
        &scenario.down,
        &["apply", "--auto-approve", "--lock=false", "."],
    );
    assert_success(&format!("{case}: apply"), &apply);
    assert_eq!(apply.status.code(), Some(0));
    assert!(scenario.down.join("carina.state.json").is_file());
    let state = scenario.state();
    let mut actual = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|resource| {
            assert_eq!(
                resource["resource_type"], "test.resource",
                "{case}: {state}"
            );
            assert_eq!(resource["current"]["kind"], "applied", "{case}: {state}");
            resource["current"]["attributes"]["name"].as_str().unwrap()
        })
        .collect::<Vec<_>>();
    let mut expected = expected_names.to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "{case}: {state}");
    assert_eq!(
        scenario
            .operations()
            .lines()
            .filter(|op| op.starts_with("create test.resource."))
            .count(),
        expected.len(),
        "{case}: {}",
        scenario.operations()
    );
    assert_eq!(
        file_contents(&scenario.up.join("carina.state.json")),
        up_before
    );
    scenario
}

fn reviewed_static_rejection(case: &str, message: &str) {
    let scenario = Scenario::from_fixture(case);
    scenario.add_unpublished_export("extra");
    let mut failures = Vec::new();
    static_rejection(&scenario, message, &mut failures);
    assert!(failures.is_empty(), "{case}: {}", failures.join("\n\n"));
}

#[test]
fn review_managed_for_unknown_stops_before_refresh() {
    reviewed_consumed_shape("review_managed_for_unknown", "extra");
}

#[test]
fn review_apply_time_data_source_stops_before_refresh() {
    reviewed_consumed_shape("review_apply_time_data_source", "extra");
}

#[test]
fn review_managed_for_known_stops_before_refresh() {
    reviewed_consumed_shape("review_managed_for_known", "extra");
}

#[test]
fn review_missing_index_stops_before_refresh() {
    reviewed_consumed_shape("review_missing_index", "extras");
}

#[test]
fn review_bare_alias_member_stops_before_refresh() {
    reviewed_consumed_shape("review_bare_alias_member", "extra");
}

#[test]
fn review_map_for_body_stops_before_refresh() {
    reviewed_consumed_shape("review_map_for_body", "extra");
}

#[test]
fn review_for_used_local_stops_before_refresh() {
    reviewed_consumed_shape("review_for_used_local", "extra");
}

#[test]
fn review_bound_managed_for_stops_before_refresh() {
    reviewed_consumed_shape("review_bound_managed_for", "extra");
}

#[test]
fn review_let_data_source_stops_before_refresh() {
    reviewed_consumed_shape("review_let_data_source", "extra");
}

#[test]
fn review_let_managed_for_body_stops_before_refresh() {
    reviewed_consumed_shape("review_let_managed_for_body", "extra");
}

#[test]
fn review_let_function_argument_stops_before_refresh() {
    reviewed_consumed_shape("review_let_function_argument", "extra");
}

#[test]
fn review_module_data_source_stops_before_refresh() {
    reviewed_consumed_shape("review_module_data_source", "extra");
}

#[test]
fn review_module_managed_for_stops_before_refresh() {
    reviewed_consumed_shape("review_module_managed_for", "extra");
}

#[test]
fn review_let_apply_time_attribute_stops_before_refresh() {
    reviewed_consumed_shape("review_let_apply_time_attribute", "extra");
}

#[test]
fn review_map_index_stops_before_refresh() {
    reviewed_consumed_shape("review_map_index", "extra");
}

#[test]
fn review_module_for_iterable_stops_before_refresh() {
    reviewed_consumed_shape("review_module_for_iterable", "extras");
}

#[test]
fn review_defaulted_constraint_stops_before_refresh() {
    reviewed_consumed_shape("review_defaulted_constraint", "extra");
}

#[test]
fn review_multi_argument_require_stops_before_refresh() {
    reviewed_consumed_shape("review_multi_argument_require", "extra");
}

#[test]
fn review_forwarded_constraint_stops_before_refresh() {
    reviewed_consumed_shape("review_forwarded_constraint", "extra");
}

#[test]
fn review_short_circuited_require_stops_before_refresh() {
    reviewed_consumed_shape("review_short_circuited_require", "extra");
}

#[test]
fn review_wait_upstream_rhs_stays_rejected() {
    reviewed_static_rejection(
        "review_wait_upstream_rhs",
        "cannot resolve `up.extra` as an enum value of `r.name`",
    );
}

#[test]
fn review_unknown_provider_attribute_stays_rejected() {
    reviewed_static_rejection(
        "review_unknown_provider_attribute",
        "Unknown attribute 'validate_delay_millis'",
    );
}

#[test]
fn review_wait_upstream_target_stays_rejected() {
    reviewed_static_rejection(
        "review_wait_upstream_target",
        "target binding `up` is not a known resource",
    );
}

#[test]
fn review_let_unknown_provider_attribute_stays_rejected() {
    reviewed_static_rejection(
        "review_let_unknown_provider_attribute",
        "Unknown attribute 'validate_delay_millis'",
    );
}

#[test]
fn review_wait_interpolation_stays_rejected() {
    reviewed_static_rejection(
        "review_wait_interpolation",
        "interpolation is not supported in a `wait` condition",
    );
}

#[test]
fn review_module_wait_argument_stays_rejected() {
    reviewed_static_rejection(
        "review_module_wait_argument",
        "cannot resolve `n` as an enum value",
    );
}

#[test]
fn review_function_lexical_let_stays_rejected() {
    reviewed_static_rejection(
        "review_function_lexical_let",
        "function 'f': return value: expected String, got enum identifier v",
    );
}

#[test]
fn review_root_argument_default_stays_rejected() {
    reviewed_static_rejection(
        "review_root_argument_default",
        "backend blocks are not allowed inside modules",
    );
}

#[test]
fn review_coalesced_and_published_values_plan_and_apply() {
    // big.crn repeats one shape 3,000 times; three distinct values pin it here.
    let scenario = reviewed_success(
        "review_coalesced_values",
        &[
            "D-X",
            "up-name",
            "l1",
            "d1",
            "d2",
            "deep-default",
            "fn-d",
            "let-default",
            "r0-up-name",
            "r1-up-name",
            "r2-up-name",
        ],
    );
    let state = scenario.state();
    for index in 0..3 {
        let name = format!("r{index}-up-name");
        let resource = state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["current"]["attributes"]["name"] == name)
            .unwrap();
        assert_eq!(
            resource["current"]["attributes"]["comment"],
            format!("c{index}")
        );
    }
}

#[test]
fn review_unused_body_lets_and_untaken_branches_plan_and_apply() {
    reviewed_success(
        "review_unused_control_flow",
        &["sibling", "yes", "y", "src", "loop", "static"],
    );
}

#[test]
fn review_uncalled_parameterized_functions_plan_and_apply() {
    reviewed_success("review_unused_functions", &["unused-functions"]);
}

#[test]
fn review_coalesced_managed_for_values_plan_and_apply() {
    reviewed_success("review_coalesced_loops", &["src", "a-d", "a-local-d"]);
}

#[test]
fn review_coalesced_forwarded_and_local_module_arguments_plan_and_apply() {
    reviewed_success(
        "review_coalesced_module_arguments",
        &["sibling", "dflt", "child-dflt"],
    );
}

#[test]
fn review_unused_forwarded_arguments_plan_and_apply() {
    reviewed_success(
        "review_unused_forwarded_arguments",
        &[
            "sibling",
            "direct-child",
            "direct-grandchild",
            "aliased-child",
            "aliased-grandchild",
        ],
    );
}

#[test]
fn review_defaulted_constraint_coalesce_runs_validation() {
    let scenario = reviewed_success(
        "review_defaulted_constraint_coalesce",
        &["sibling", "child"],
    );
    let main = scenario.down.join("main.crn");
    let accepted = fs::read_to_string(&main).unwrap();
    assert!(accepted.contains(r#"up.extra ?? "d""#));
    fs::write(
        &main,
        accepted.replace(r#"up.extra ?? "d""#, r#"up.extra ?? "bad""#),
    )
    .unwrap();
    reviewed_constraint_failure(&scenario, "argument 'n': bad-n (got 'bad')");
}

fn reviewed_constraint_failure(scenario: &Scenario, message: &str) {
    let state_before = file_contents(&scenario.down.join("carina.state.json"));
    let mock_before = file_contents(&scenario.mock_state);
    for args in [
        vec!["plan", "."],
        vec!["apply", "--auto-approve", "--lock=false", "."],
    ] {
        scenario.clear_operation_log();
        let output = scenario.carina(&scenario.down, &args);
        let rendered = output_text(&output);
        assert!(!output.status.success(), "{rendered}");
        assert!(rendered.contains(message), "{rendered}");
        assert!(
            scenario
                .operations()
                .lines()
                .all(|op| op.starts_with("read ")),
            "{}",
            scenario.operations()
        );
        assert_eq!(
            file_contents(&scenario.down.join("carina.state.json")),
            state_before
        );
        assert_eq!(file_contents(&scenario.mock_state), mock_before);
    }
}

#[test]
fn review_defaulted_constraint_published_value_plans_and_applies() {
    let scenario = reviewed_success(
        "review_defaulted_constraint_published",
        &["sibling", "child"],
    );
    // The supplied value must win over the parameter's "dflt" default.
    let module = scenario.down.join("mod/main.crn");
    let accepted = fs::read_to_string(&module).unwrap();
    assert!(accepted.contains(r#"n != "bad""#));
    fs::write(
        &module,
        accepted.replace(r#"n != "bad""#, r#"n != "up-name""#),
    )
    .unwrap();
    reviewed_constraint_failure(&scenario, "argument 'n': bad-n (got 'up-name')");
}
