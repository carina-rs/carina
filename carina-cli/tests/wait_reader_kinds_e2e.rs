//! Waits must gate every scheduled reader, including reads and deferred loops (#4722, #4710).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

#[derive(Clone, Copy)]
enum Reader {
    DataSource,
    DeferredBody,
    DeferredIterable,
}

impl Reader {
    fn files(self) -> [(&'static str, &'static str); 2] {
        match self {
            Self::DataSource => [
                (
                    "main.crn",
                    r#"let cert = mock.test.resource {
  name_prefix = "certa-"
  comment = "ready"
  replacement_key = "k1"
}
let cert_issued = wait cert { until = cert.comment == "ready" }
"#,
                ),
                (
                    "lookup.crn",
                    r#"let lookup = read mock.iam.Roles { name_regex = cert_issued.identifier }
"#,
                ),
            ],
            Self::DeferredBody => [
                (
                    "main.crn",
                    r#"let producer = mock.test.deferred_source { name = "p" }
let r = mock.test.resource { name = "a"  comment = "ready" }
let ready = wait r { until = r.comment == "ready" }
"#,
                ),
                (
                    "rs.crn",
                    r#"let rs = for x in producer.generated_strings {
  mock.test.resource { name = x  comment = ready.identifier }
}
"#,
                ),
            ],
            Self::DeferredIterable => [
                (
                    "main.crn",
                    r#"let producer = mock.test.deferred_source { name = "p" }
let ready = wait producer { until = producer.name == "p" }
"#,
                ),
                (
                    "dist.crn",
                    r#"let ds = for x in ready.generated_strings {
  mock.test.resource { name = "d-${x}"  comment = ready.name }
}
"#,
                ),
            ],
        }
    }

    fn wait_binding(self) -> &'static str {
        match self {
            Self::DataSource => "cert_issued",
            Self::DeferredBody | Self::DeferredIterable => "ready",
        }
    }

    fn target(self) -> (&'static str, &'static str) {
        match self {
            Self::DataSource => ("test.resource", "cert"),
            Self::DeferredBody => ("test.resource", "r"),
            Self::DeferredIterable => ("test.deferred_source", "producer"),
        }
    }

    fn reader_completion(self) -> &'static str {
        match self {
            Self::DataSource => "✓ Read mock.iam.Roles lookup",
            Self::DeferredBody => "✓ Create mock.test.resource rs.",
            Self::DeferredIterable => "✓ Create mock.test.resource ds.",
        }
    }

    fn reader_operation(self) -> &'static str {
        match self {
            Self::DataSource => "read iam.Roles.lookup",
            Self::DeferredBody => "create test.resource.rs.",
            Self::DeferredIterable => "create test.resource.ds.",
        }
    }
}

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    reader: Reader,
}

impl Scenario {
    fn fresh(reader: Reader) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
            reader,
        };
        fs::write(scenario.project.join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(
            scenario.project.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        for (name, contents) in reader.files() {
            fs::write(scenario.project.join(name), contents).unwrap();
        }
        if matches!(reader, Reader::DataSource) {
            fs::write(
                scenario.project.join("mock-state.json"),
                serde_json::json!({
                    "version": 3,
                    "states": {},
                    "data_sources": { "iam.Roles.lookup": { "names_from_name_regex": true } },
                })
                .to_string(),
            )
            .unwrap();
        }
        scenario.carina(&["init", "."]);
        // In particular, the wait-backed iterable is valid before any apply.
        scenario.carina(&["validate", "."]);
        scenario
    }

    fn carina(&self, args: &[&str]) -> Output {
        let output = self.carina_output(args);
        assert!(
            output.status.success(),
            "carina {} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    fn carina_output(&self, args: &[&str]) -> Output {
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
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .env("CARINA_MOCK_GENERATED_STRINGS", r#"["one", "two"]"#)
            .args(args)
            .output()
            .expect("run carina")
    }

    fn assert_wait_node(&self, output: &Output) {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let node = format!("> {} (until ", self.reader.wait_binding());
        assert!(
            stdout.contains(&node),
            "the plan must retain the {} wait node; stdout:\n{stdout}",
            self.reader.wait_binding(),
        );
    }

    fn assert_wait_effect(&self, effects: &Value) {
        let reader_kind = match self.reader {
            Reader::DataSource => "Read",
            Reader::DeferredBody | Reader::DeferredIterable => "DeferredCreate",
        };
        assert!(
            effects
                .as_array()
                .unwrap()
                .iter()
                .any(|effect| effect.get(reader_kind).is_some()),
            "the fixture must retain its {reader_kind} reader effect: {effects:#}",
        );
        assert!(
            effects
                .as_array()
                .unwrap()
                .iter()
                .any(|effect| { effect["Wait"]["id"]["identity"] == self.reader.wait_binding() }),
            "the plan must contain a Wait effect for {}: {effects:#}",
            self.reader.wait_binding(),
        );
    }

    fn assert_plans(&self) {
        self.assert_wait_node(&self.carina(&["plan", "."]));
        let json = self.carina(&["plan", "--json", "."]);
        let plan: Value = serde_json::from_slice(&json.stdout).expect("parse JSON plan");
        self.assert_wait_effect(&plan["plan"]["effects"]);
    }

    fn assert_applied_in_order(&self, output: &Output) {
        let (target_type, target_binding) = self.reader.target();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let position = |needle: &str| {
            stdout
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle:?}; stdout:\n{stdout}"))
        };
        let target = position(&format!("✓ Create mock.{target_type} {target_binding}"));
        let wait = position(&format!("✓ Wait {}", self.reader.wait_binding()));
        let reader = position(self.reader.reader_completion());
        assert!(
            target < wait && wait < reader,
            "target create, wait, and reader must complete in order; stdout:\n{stdout}",
        );

        let operations = fs::read_to_string(self.project.join("operations.log")).unwrap();
        let operation_position = |needle: &str| {
            operations
                .lines()
                .position(|line| line.starts_with(needle))
                .unwrap_or_else(|| panic!("missing {needle:?}; operations:\n{operations}"))
        };
        let target = operation_position(&format!("create {target_type}.{target_binding}"));
        let wait_poll = operation_position(&format!("read {target_type}.{target_binding}"));
        let reader = operation_position(self.reader.reader_operation());
        assert!(
            target < wait_poll && wait_poll < reader,
            "target create, wait poll, and reader must run in order; operations:\n{operations}",
        );
    }

    fn assert_no_changes(&self) {
        let plan = self.carina(&["plan", "."]);
        let stdout = String::from_utf8_lossy(&plan.stdout);
        assert!(
            stdout.contains("No changes. Infrastructure is up-to-date."),
            "apply must converge; stdout:\n{stdout}",
        );
        assert!(
            !stdout.contains(&format!("> {}", self.reader.wait_binding())),
            "the converged plan must omit the wait node; stdout:\n{stdout}",
        );
    }
}

fn live_apply(reader: Reader) {
    let scenario = Scenario::fresh(reader);
    scenario.assert_plans();
    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let apply = scenario.carina(&["apply", "--auto-approve", "."]);
    scenario.assert_applied_in_order(&apply);
    scenario.assert_no_changes();
}

fn saved_plan_apply(reader: Reader) {
    let scenario = Scenario::fresh(reader);
    scenario.assert_plans();
    let plan = scenario.carina(&["plan", "--out", "p.plan", "."]);
    scenario.assert_wait_node(&plan);
    let saved: Value =
        serde_json::from_slice(&fs::read(scenario.project.join("p.plan")).unwrap()).unwrap();
    scenario.assert_wait_effect(&saved["plan"]["effects"]);
    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let apply = scenario.carina(&["apply", "--auto-approve", "p.plan"]);
    scenario.assert_applied_in_order(&apply);
    scenario.assert_no_changes();
}

#[test]
fn wait_data_source_reader_live_apply() {
    live_apply(Reader::DataSource);
}

#[test]
fn wait_deferred_body_reader_live_apply() {
    live_apply(Reader::DeferredBody);
}

#[test]
fn wait_deferred_iterable_reader_live_apply() {
    live_apply(Reader::DeferredIterable);
}

#[test]
fn wait_data_source_reader_saved_plan_apply() {
    saved_plan_apply(Reader::DataSource);
}

#[test]
fn wait_deferred_body_reader_saved_plan_apply() {
    saved_plan_apply(Reader::DeferredBody);
}

#[test]
fn wait_deferred_iterable_reader_saved_plan_apply() {
    saved_plan_apply(Reader::DeferredIterable);
}

#[derive(Clone, Copy)]
enum PlanReadCase {
    NoChange,
    UpdateSatisfied,
    UpdateUnsatisfied,
    Cycle,
}

fn write_plan_read_configuration(scenario: &Scenario, status: Option<&str>, tag: Option<&str>) {
    let tags = tag
        .map(|tag| format!("  tags = {{ a = \"{tag}\" }}\n"))
        .unwrap_or_default();
    let wait = status
        .map(|status| {
            format!(
                "let cert_issued = wait cert {{ until = cert.comment == \"{status}\"  timeout = 1s }}\n"
            )
        })
        .unwrap_or_default();
    fs::write(
        scenario.project.join("main.crn"),
        format!(
            "let cert = mock.test.resource {{\n  name = \"c\"\n  comment = \"ready\"\n{tags}}}\n{wait}"
        ),
    )
    .unwrap();
    let binding = if status.is_some() {
        "cert_issued"
    } else {
        "cert"
    };
    fs::write(
        scenario.project.join("lookup.crn"),
        format!("let lookup = read mock.iam.Roles {{ name_regex = {binding}.identifier }}\n"),
    )
    .unwrap();
}

fn assert_completed_read_does_not_emit_wait(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        (stdout.contains("Data sources read during plan:")
            && stdout.contains("<= mock.iam.Roles lookup"))
            || stdout.contains("No changes. Infrastructure is up-to-date."),
        "lookup must have completed during planning; stdout:\n{stdout}",
    );
    assert!(
        !stdout.contains("> cert_issued"),
        "a read completed during plan must not retain the cert_issued wait; stdout:\n{stdout}",
    );
}

const PLAN_READ_ERROR: &str = "mock.iam.Roles.lookup: data source was read during planning before wait `cert_issued` on target `mock.test.resource.cert` could hold; this combination is not supported yet. If the read does not need to wait, reference `cert` directly instead of `cert_issued`.";

fn assert_plan_read_error(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "planning must reject a completed read taken before its wait could hold; stdout:\n{stdout}\nstderr:\n{stderr}",
    );
    assert!(stderr.contains(PLAN_READ_ERROR), "{stderr}");
}

fn plan_time_read_apply(case: PlanReadCase, saved: bool) {
    let scenario = Scenario::fresh(Reader::DataSource);
    match case {
        PlanReadCase::NoChange => write_plan_read_configuration(&scenario, None, None),
        PlanReadCase::UpdateSatisfied | PlanReadCase::UpdateUnsatisfied => {
            write_plan_read_configuration(&scenario, Some("ready"), Some("1"));
        }
        PlanReadCase::Cycle => {
            write_plan_read_configuration(&scenario, None, None);
            fs::write(scenario.project.join("lookup.crn"), "").unwrap();
        }
    }
    scenario.carina(&["apply", "--auto-approve", "."]);
    match case {
        PlanReadCase::NoChange => {
            write_plan_read_configuration(&scenario, Some("notyet"), None);
        }
        PlanReadCase::UpdateSatisfied => {
            write_plan_read_configuration(&scenario, Some("ready"), Some("2"));
        }
        PlanReadCase::UpdateUnsatisfied => {
            write_plan_read_configuration(&scenario, Some("notyet"), Some("3"));
        }
        PlanReadCase::Cycle => {
            fs::write(
                scenario.project.join("main.crn"),
                r#"let cert = mock.test.resource { name = "c"  comment = lookup.names[0] }
let cert_issued = wait cert { until = cert.comment == "c-id" }
"#,
            )
            .unwrap();
            fs::write(
                scenario.project.join("lookup.crn"),
                "let lookup = read mock.iam.Roles { name_regex = cert_issued.identifier }\n",
            )
            .unwrap();
        }
    }
    scenario.carina(&["validate", "."]);

    fs::write(scenario.project.join("operations.log"), "").unwrap();
    assert_plan_read_error(&scenario.carina_output(&["plan", "."]));
    if saved {
        assert_plan_read_error(&scenario.carina_output(&["plan", "--out", "rejected.plan", "."]));
        assert!(
            !scenario.project.join("rejected.plan").exists(),
            "an erroneous plan must not be saved",
        );
        let apply = scenario.carina_output(&["apply", "--auto-approve", "rejected.plan"]);
        assert!(!apply.status.success(), "an unsaved plan cannot be applied");
    } else {
        assert_plan_read_error(&scenario.carina_output(&["apply", "--auto-approve", "."]));
    }
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    assert!(
        operations.lines().all(|line| line.starts_with("read ")),
        "a planning error must prevent all mutations:\n{operations}",
    );
    assert_eq!(
        operations
            .lines()
            .filter(|line| *line == "read test.resource.cert")
            .count(),
        2,
        "only planning refreshes may read cert; there must be no wait poll:\n{operations}",
    );
    assert_eq!(
        operations
            .lines()
            .filter(|line| *line == "read iam.Roles.lookup")
            .count(),
        2,
        "each planning attempt must have completed the lookup read:\n{operations}",
    );
}

fn supported_plan_time_read_apply(plain_resource: bool, saved: bool) {
    let scenario = Scenario::fresh(Reader::DataSource);
    if plain_resource {
        write_plan_read_configuration(&scenario, None, Some("1"));
    } else {
        write_plan_read_configuration(&scenario, Some("ready"), None);
    }
    scenario.carina(&["apply", "--auto-approve", "."]);
    if plain_resource {
        write_plan_read_configuration(&scenario, Some("notyet"), Some("2"));
        fs::write(
            scenario.project.join("lookup.crn"),
            "let lookup = read mock.iam.Roles { name_regex = cert.identifier }\n",
        )
        .unwrap();
    }

    let plan = scenario.carina(&["plan", "."]);
    assert_completed_read_does_not_emit_wait(&plan);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    if !plain_resource {
        assert!(
            stdout.contains("No changes. Infrastructure is up-to-date."),
            "{stdout}"
        );
    } else {
        assert!(stdout.contains("~ mock.test.resource cert"), "{stdout}");
    }
    let json = scenario.carina(&["plan", "--json", "."]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let effects = json["plan"]["effects"].as_array().unwrap();
    assert!(effects.iter().any(|effect| effect.get("Read").is_some()));
    assert!(
        effects.iter().all(|effect| effect.get("Wait").is_none()),
        "{json:#}"
    );

    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let apply = if saved {
        let plan = scenario.carina(&["plan", "--out", "completed-read.plan", "."]);
        assert_completed_read_does_not_emit_wait(&plan);
        scenario.carina(&["apply", "--auto-approve", "completed-read.plan"])
    } else {
        scenario.carina(&["apply", "--auto-approve", "."])
    };
    let stdout = String::from_utf8_lossy(&apply.stdout);
    assert!(!stdout.contains("Wait cert_issued"), "{stdout}");
    if !plain_resource {
        assert!(stdout.contains("No changes"), "{stdout}");
    } else {
        assert!(
            stdout.contains("✓ Update mock.test.resource cert"),
            "{stdout}"
        );
    }
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    assert_eq!(
        operations
            .lines()
            .filter(|line| *line == "read test.resource.cert")
            .count(),
        if saved { 2 } else { 1 },
        "only planning refresh and saved-plan drift checking may read cert; no wait poll is needed:\n{operations}",
    );
    assert_eq!(
        operations
            .lines()
            .filter(|line| *line == "read iam.Roles.lookup")
            .count(),
        1,
        "lookup must run once during planning:\n{operations}",
    );
    let mutations: Vec<_> = operations
        .lines()
        .filter(|line| !line.starts_with("read "))
        .collect();
    let expected = if plain_resource {
        vec!["update test.resource.cert"]
    } else {
        Vec::new()
    };
    assert_eq!(mutations, expected, "{operations}");
    scenario.assert_no_changes();
}

#[test]
fn wait_plan_time_read_no_change_live_apply() {
    plan_time_read_apply(PlanReadCase::NoChange, false);
}

#[test]
fn wait_plan_time_read_no_change_saved_plan_apply() {
    plan_time_read_apply(PlanReadCase::NoChange, true);
}

#[test]
fn wait_plan_time_read_update_satisfied_live_apply() {
    plan_time_read_apply(PlanReadCase::UpdateSatisfied, false);
}

#[test]
fn wait_plan_time_read_update_satisfied_saved_plan_apply() {
    plan_time_read_apply(PlanReadCase::UpdateSatisfied, true);
}

#[test]
fn wait_plan_time_read_update_unsatisfied_live_apply() {
    plan_time_read_apply(PlanReadCase::UpdateUnsatisfied, false);
}

#[test]
fn wait_plan_time_read_update_unsatisfied_saved_plan_apply() {
    plan_time_read_apply(PlanReadCase::UpdateUnsatisfied, true);
}

#[test]
fn wait_plan_time_read_cycle_live_apply() {
    plan_time_read_apply(PlanReadCase::Cycle, false);
}

#[test]
fn wait_plan_time_read_cycle_saved_plan_apply() {
    plan_time_read_apply(PlanReadCase::Cycle, true);
}

#[test]
fn wait_plan_time_read_satisfied_unchanged_live_apply() {
    supported_plan_time_read_apply(false, false);
}

#[test]
fn wait_plan_time_read_satisfied_unchanged_saved_plan_apply() {
    supported_plan_time_read_apply(false, true);
}

#[test]
fn wait_plan_time_read_plain_resource_update_live_apply() {
    supported_plan_time_read_apply(true, false);
}

#[test]
fn wait_plan_time_read_plain_resource_update_saved_plan_apply() {
    supported_plan_time_read_apply(true, true);
}

fn moved_wait_target_apply(saved: bool) {
    let scenario = Scenario::fresh(Reader::DataSource);
    write_plan_read_configuration(&scenario, Some("ready"), None);
    scenario.carina(&["apply", "--auto-approve", "."]);
    fs::write(
        scenario.project.join("main.crn"),
        r#"moved { from = mock.test.resource 'cert'  to = mock.test.resource 'cert2' }
let cert2 = mock.test.resource { name = "c"  comment = "ready" }
let cert_issued = wait cert2 { until = cert2.comment == "ready"  timeout = 1s }
"#,
    )
    .unwrap();
    scenario.carina(&["validate", "."]);
    assert_completed_read_does_not_emit_wait(&scenario.carina(&["plan", "."]));
    let json = scenario.carina(&["plan", "--json", "."]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    let effects = json["plan"]["effects"].as_array().unwrap();
    assert!(
        effects.iter().any(|effect| effect.get("Move").is_some()),
        "{json:#}"
    );
    assert!(
        effects.iter().any(|effect| effect.get("Read").is_some()),
        "{json:#}"
    );
    assert!(
        effects.iter().all(|effect| effect.get("Wait").is_none()),
        "{json:#}"
    );

    fs::write(scenario.project.join("operations.log"), "").unwrap();
    let apply = if saved {
        assert_completed_read_does_not_emit_wait(&scenario.carina(&[
            "plan",
            "--out",
            "moved.plan",
            ".",
        ]));
        scenario.carina(&["apply", "--auto-approve", "moved.plan"])
    } else {
        scenario.carina(&["apply", "--auto-approve", "."])
    };
    let stdout = String::from_utf8_lossy(&apply.stdout);
    assert!(!stdout.contains("Wait cert_issued"), "{stdout}");
    let operations = fs::read_to_string(scenario.project.join("operations.log")).unwrap();
    assert!(
        operations.lines().all(|line| line.starts_with("read ")),
        "a pure move must not mutate remote resources:\n{operations}",
    );
    assert_eq!(
        operations
            .lines()
            .filter(|line| line.starts_with("read test.resource."))
            .count(),
        if saved { 2 } else { 1 },
        "only planning refresh and saved-plan drift checking may read the target; no wait poll:\n{operations}",
    );
    assert_eq!(
        operations
            .lines()
            .filter(|line| *line == "read iam.Roles.lookup")
            .count(),
        1,
        "lookup must complete during planning:\n{operations}",
    );
    scenario.assert_no_changes();
}

#[test]
fn wait_plan_time_read_moved_target_live_apply() {
    moved_wait_target_apply(false);
}

#[test]
fn wait_plan_time_read_moved_target_saved_plan_apply() {
    moved_wait_target_apply(true);
}
