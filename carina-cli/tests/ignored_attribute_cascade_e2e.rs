//! Ignored reads and outside map keys must not cause dependent updates.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn new(readers: &str) -> Self {
        let scenario = Self::project();
        scenario.producer("alpha");
        scenario.write("readers.crn", readers);
        success("init", &scenario.carina(&["init", "."]));
        scenario
    }

    fn with_main(main: &str) -> Self {
        let scenario = Self::project();
        scenario.write("main.crn", main);
        success("init", &scenario.carina(&["init", "."]));
        scenario
    }

    fn project() -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let scenario = Self {
            project: temp.path().to_path_buf(),
            _temp: temp,
        };
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.project.join(file), text).expect("write configuration");
    }

    fn producer(&self, name: &str) {
        self.write(
            "producer.crn",
            &format!("let r = mock.test.resource {{ name = '{name}' }}\n"),
        );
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
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .env(
                "CARINA_MOCK_UPDATE_REQUEST_LOG",
                self.project.join("requests.jsonl"),
            )
            .args(args)
            .output()
            .expect("run carina")
    }

    fn apply(&self) {
        self.clear_logs();
        success(
            "apply",
            &self.carina(&["apply", "--auto-approve", "--lock=false", "."]),
        );
    }

    fn clear_logs(&self) {
        self.write("operations.log", "");
        self.write("requests.jsonl", "");
    }

    fn plan(&self, extra_args: &[&str]) -> String {
        let mut args = vec!["plan", "."];
        args.extend_from_slice(extra_args);
        let output = self.carina(&args);
        success("plan", &output);
        assert!(self.mutations().is_empty(), "plan must only read");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn json(&self, file: &str) -> Value {
        serde_json::from_slice(&fs::read(self.project.join(file)).expect("read JSON"))
            .expect("parse JSON")
    }

    fn current(&self, binding: &str) -> Value {
        self.json("carina.state.json")["resources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["binding"] == binding)
            .unwrap_or_else(|| panic!("missing state for {binding}"))["current"]
            .clone()
    }

    fn provider_attributes(&self, binding: &str) -> Value {
        let current = self.current(binding);
        let identifier = current["identifier"].as_str().unwrap();
        self.json("mock-state.json")["states"][identifier].clone()
    }

    fn add_outside_tag(&self) {
        let current = self.current("e");
        let identifier = current["identifier"].as_str().unwrap();
        let mut provider = self.json("mock-state.json");
        provider["states"][identifier]["tags"]
            .as_object_mut()
            .expect("reader's real tags")
            .insert("outside".into(), Value::String("1".into()));
        fs::write(
            self.project.join("mock-state.json"),
            serde_json::to_vec_pretty(&provider).unwrap(),
        )
        .expect("add outside tag to real object");
        self.clear_logs();
    }

    fn update_ops(&self, binding: &str) -> Vec<Value> {
        let log =
            fs::read_to_string(self.project.join("operations.log")).expect("read operation log");
        let updates = log
            .lines()
            .filter(|line| line.starts_with("update "))
            .collect::<Vec<_>>();
        let requests = fs::read_to_string(self.project.join("requests.jsonl"))
            .expect("read update request log")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("parse update request"))
            .collect::<Vec<_>>();
        assert_eq!(updates.len(), requests.len(), "each update must be logged");
        let expected = format!("update test.resource.{binding}");
        // These dependent updates run in order; requests contain no resource ID.
        updates
            .into_iter()
            .zip(requests)
            .filter(|(operation, _)| *operation == expected.as_str())
            .flat_map(|(_, request)| request["ops"].as_array().expect("patch ops").clone())
            .collect()
    }

    fn mutations(&self) -> Vec<String> {
        let mut operations = fs::read_to_string(self.project.join("operations.log"))
            .expect("read operation log")
            .lines()
            .filter(|line| {
                line.starts_with("create ")
                    || line.starts_with("update ")
                    || line.starts_with("delete ")
            })
            .map(str::to_owned)
            .collect::<Vec<_>>();
        operations.sort();
        operations
    }
}

fn success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

const IGNORED_TAG_BEFORE: &str = r#"let r = mock.test.resource { name = 'r1' }
let e = mock.test.resource {
  name = 'e'
  tags = { k = r.identifier }
  directives { ignore_changes = [tags['k']] }
}
"#;

const STABLE_TAG_BEFORE: &str = r#"let r = mock.test.resource { name = 'r1' comment = 'c' }
let e = mock.test.resource {
  name = 'e'
  tags = { a = r.comment }
}
"#;

const COMMENT_UPDATE_BEFORE: &str = r#"let r = mock.test.resource { name = 'r' comment = '1' }
let e = mock.test.resource {
  name = 'e'
  comment = r.comment
  tags = { a = r.name }
}
"#;

fn assert_plan_summary(plan: &str, expected: &str) {
    assert_eq!(
        plan.lines().find(|line| line.starts_with("Plan:")),
        Some(expected),
        "{plan}",
    );
}

fn assert_comment_only_update(scenario: &Scenario, binding: &str, comment: &str) {
    let ops = scenario.update_ops(binding);
    assert_eq!(ops.len(), 1, "reader must receive only comment: {ops:#?}");
    assert_eq!(ops[0]["key"], "comment", "{ops:#?}");
    assert_eq!(ops[0]["value"], comment, "{ops:#?}");
    let attributes = scenario.provider_attributes(binding);
    assert_eq!(attributes["name"], "e");
    assert_eq!(attributes["comment"], comment);
    assert_eq!(attributes["tags"]["outside"], "1");
}

#[test]
fn ignored_map_key_with_outside_tag_does_not_update_reader_of_replacement() {
    let scenario = Scenario::with_main(IGNORED_TAG_BEFORE);
    scenario.apply();
    let original = scenario.provider_attributes("e")["tags"]["k"].clone();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &IGNORED_TAG_BEFORE.replace("name = 'r1'", "name = 'r2'"),
    );

    let plan = scenario.plan(&[]);
    scenario.apply();

    assert_plan_summary(
        &plan,
        "Plan: 0 to add, 0 to change, 1 to replace, 0 to destroy.",
    );
    assert_eq!(
        scenario.mutations(),
        ["create test.resource.r", "delete test.resource.r"],
    );
    assert!(scenario.update_ops("e").is_empty());
    let attributes = scenario.provider_attributes("e");
    assert_eq!(attributes["tags"]["k"], original);
    assert_eq!(attributes["tags"]["outside"], "1");
    assert_eq!(scenario.provider_attributes("r")["name"], "r2");
}

#[test]
fn unchanged_map_reference_with_outside_tag_does_not_update_reader_of_replacement() {
    let scenario = Scenario::with_main(STABLE_TAG_BEFORE);
    scenario.apply();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &STABLE_TAG_BEFORE.replace("name = 'r1'", "name = 'r2'"),
    );

    let plan = scenario.plan(&[]);
    scenario.apply();

    assert_plan_summary(
        &plan,
        "Plan: 0 to add, 0 to change, 1 to replace, 0 to destroy.",
    );
    assert_eq!(
        scenario.mutations(),
        ["create test.resource.r", "delete test.resource.r"],
    );
    assert!(scenario.update_ops("e").is_empty());
    let attributes = scenario.provider_attributes("e");
    assert_eq!(attributes["tags"]["a"], "c");
    assert_eq!(attributes["tags"]["outside"], "1");
    assert_eq!(scenario.provider_attributes("r")["name"], "r2");
}

#[test]
fn apply_time_widening_does_not_send_unchanged_tags_with_outside_key() {
    let scenario = Scenario::with_main(COMMENT_UPDATE_BEFORE);
    scenario.apply();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &COMMENT_UPDATE_BEFORE.replace("comment = '1'", "comment = '2'"),
    );

    let plan = scenario.plan(&[]);
    scenario.apply();

    assert_plan_summary(&plan, "Plan: 0 to add, 2 to change, 0 to destroy.");
    assert!(!plan.contains("tags:"), "{plan}");
    assert_eq!(
        scenario.mutations(),
        ["update test.resource.e", "update test.resource.r"],
    );
    assert_comment_only_update(&scenario, "e", "2");
    assert_eq!(scenario.provider_attributes("e")["tags"]["a"], "r");
}

#[test]
fn ignored_map_key_with_outside_tag_and_comment_change_sends_only_comment() {
    let scenario = Scenario::with_main(IGNORED_TAG_BEFORE);
    scenario.apply();
    let original = scenario.provider_attributes("e")["tags"]["k"].clone();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &IGNORED_TAG_BEFORE
            .replace("name = 'r1'", "name = 'r2'")
            .replace("name = 'e'", "name = 'e'\n  comment = 'z'"),
    );

    let plan = scenario.plan(&[]);
    scenario.apply();

    assert_plan_summary(
        &plan,
        "Plan: 0 to add, 1 to change, 1 to replace, 0 to destroy.",
    );
    assert_eq!(
        scenario.mutations(),
        [
            "create test.resource.r",
            "delete test.resource.r",
            "update test.resource.e",
        ],
    );
    assert_comment_only_update(&scenario, "e", "z");
    assert_eq!(scenario.provider_attributes("e")["tags"]["k"], original);
}

#[test]
fn saved_plan_apply_does_not_send_unchanged_tags_with_outside_key() {
    let scenario = Scenario::with_main(COMMENT_UPDATE_BEFORE);
    scenario.apply();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &COMMENT_UPDATE_BEFORE.replace("comment = '1'", "comment = '2'"),
    );

    let plan = scenario.plan(&["--out", "saved.plan.json"]);
    scenario.clear_logs();
    success(
        "apply saved plan",
        &scenario.carina(&["apply", "--auto-approve", "--lock=false", "saved.plan.json"]),
    );

    assert_plan_summary(&plan, "Plan: 0 to add, 2 to change, 0 to destroy.");
    assert!(!plan.contains("tags:"), "{plan}");
    assert_eq!(
        scenario.mutations(),
        ["update test.resource.e", "update test.resource.r"],
    );
    assert_comment_only_update(&scenario, "e", "2");
    assert_eq!(scenario.provider_attributes("e")["tags"]["a"], "r");
}

#[test]
fn moved_reader_apply_does_not_send_unchanged_tags_with_outside_key() {
    let scenario = Scenario::with_main(COMMENT_UPDATE_BEFORE);
    scenario.apply();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &COMMENT_UPDATE_BEFORE
            .replace("comment = '1'", "comment = '2'")
            .replace("let e =", "let renamed_e ="),
    );
    scenario.write(
        "moved.crn",
        "moved { from = mock.test.resource 'e' to = mock.test.resource 'renamed_e' }\n",
    );

    let plan = scenario.plan(&[]);
    scenario.apply();

    assert_plan_summary(
        &plan,
        "Plan: 0 to add, 2 to change, 0 to destroy, 1 to move.",
    );
    assert!(plan.contains("renamed_e (moved from: e)"), "{plan}");
    assert!(!plan.contains("tags:"), "{plan}");
    assert_eq!(
        scenario.mutations(),
        ["update test.resource.r", "update test.resource.renamed_e"],
    );
    assert_comment_only_update(&scenario, "renamed_e", "2");
    assert_eq!(scenario.provider_attributes("renamed_e")["tags"]["a"], "r");
}

#[test]
fn changed_map_reference_with_outside_tag_still_updates_reader_of_replacement() {
    let scenario = Scenario::with_main(STABLE_TAG_BEFORE);
    scenario.apply();
    scenario.add_outside_tag();
    scenario.write(
        "main.crn",
        &STABLE_TAG_BEFORE
            .replace("name = 'r1'", "name = 'r2'")
            .replace("comment = 'c'", "comment = 'd'"),
    );

    let plan = scenario.plan(&[]);
    scenario.apply();

    assert_plan_summary(
        &plan,
        "Plan: 0 to add, 1 to change, 1 to replace, 0 to destroy.",
    );
    assert!(plan.contains("tags:"), "{plan}");
    assert_eq!(
        scenario.mutations(),
        [
            "create test.resource.r",
            "delete test.resource.r",
            "update test.resource.e",
        ],
    );
    let ops = scenario.update_ops("e");
    assert_eq!(ops.len(), 1, "reader must receive only tags: {ops:#?}");
    assert_eq!(ops[0]["key"], "tags", "{ops:#?}");
    assert_eq!(ops[0]["value"]["a"], "d", "{ops:#?}");
    assert_eq!(scenario.provider_attributes("e")["tags"]["a"], "d");
}

fn check(readers: &str, reader_operations: &[&str]) -> (Scenario, String) {
    let scenario = Scenario::new(readers);
    scenario.apply();
    let old_identifier = scenario.current("r")["attributes"]["identifier"]
        .as_str()
        .expect("producer's original exported identifier")
        .to_string();
    scenario.write("operations.log", "");
    scenario.producer("beta");

    let plan = scenario.carina(&["plan", "."]);
    success("plan with replaced producer", &plan);
    let stdout = String::from_utf8_lossy(&plan.stdout);
    let updates = reader_operations
        .iter()
        .filter(|line| line.starts_with("update "))
        .count();
    let replacements = 1 + reader_operations
        .iter()
        .filter(|line| line.starts_with("delete "))
        .count();
    let summary =
        format!("Plan: 0 to add, {updates} to change, {replacements} to replace, 0 to destroy.");
    assert_eq!(
        stdout.lines().find(|line| line.starts_with("Plan:")),
        Some(summary.as_str()),
        "{stdout}"
    );
    assert!(scenario.mutations().is_empty(), "plan must only read");

    scenario.apply();
    let mut expected = ["create test.resource.r", "delete test.resource.r"]
        .into_iter()
        .chain(reader_operations.iter().copied())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(scenario.mutations(), expected, "readers:\n{readers}");

    scenario.apply();
    assert!(
        scenario.mutations().is_empty(),
        "second apply must not mutate"
    );
    let final_plan = scenario.carina(&["plan", "."]);
    success("final plan", &final_plan);
    let stdout = String::from_utf8_lossy(&final_plan.stdout);
    let no_changes = stdout.contains("No changes. Infrastructure is up-to-date.");
    let only_ignored_changes = readers.contains("ignore_changes")
        && stdout.lines().find(|line| line.starts_with("Plan:"))
            == Some("Plan: 0 to add, 0 to change, 0 to destroy.")
        && stdout.contains("ignored attribute(s) differ");
    assert!(
        no_changes || only_ignored_changes,
        "final plan must report no changes, or, when ignore_changes is configured, \
         zero actions with \"ignored attribute(s) differ\" notes\nreaders:\n{readers}\nstdout:\n{stdout}"
    );
    assert!(scenario.mutations().is_empty());
    (scenario, old_identifier)
}

#[test]
fn wholly_ignored_create_only_read_does_not_replace() {
    check(
        r#"let e = mock.test.resource {
  name = r.identifier
  directives { ignore_changes = [name] }
}
"#,
        &[],
    );
}

#[test]
fn wholly_ignored_read_with_prevent_destroy_plans_and_applies() {
    check(
        r#"let e = mock.test.resource {
  name = r.identifier
  directives { ignore_changes = [name] prevent_destroy = true }
}
"#,
        &[],
    );
}

#[test]
fn wholly_ignored_interpolated_read_does_not_replace() {
    check(
        r#"let e = mock.test.resource {
  name = "x-${r.identifier}"
  directives { ignore_changes = [name] }
}
"#,
        &[],
    );
}

#[test]
fn wholly_ignored_updatable_read_does_not_update() {
    check(
        r#"let e = mock.test.resource {
  name = 'e'
  comment = r.identifier
  directives { ignore_changes = [comment] }
}
"#,
        &[],
    );
}

#[test]
fn wholly_ignored_write_only_read_does_not_update() {
    check(
        r#"let e = mock.test.resource {
  name = 'e'
  password = r.identifier
  directives { ignore_changes = [password] }
}
"#,
        &[],
    );
}

#[test]
fn anonymous_wholly_ignored_read_does_not_update() {
    check(
        r#"mock.test.resource {
  name = 'e'
  comment = r.identifier
  directives { ignore_changes = [comment] }
}
"#,
        &[],
    );
}

#[test]
fn for_list_wholly_ignored_reads_do_not_update() {
    check(
        r#"let es = for n in ['e1', 'e2'] {
  mock.test.resource {
    name = n
    comment = r.identifier
    directives { ignore_changes = [comment] }
  }
}
"#,
        &[],
    );
}

#[test]
fn wholly_ignored_map_read_does_not_update() {
    check(
        r#"let e = mock.test.resource {
  name = 'e'
  tags = { k = r.identifier }
  directives { ignore_changes = [tags] }
}
"#,
        &[],
    );
}

#[test]
fn non_ignored_updatable_read_updates_and_preserves_ignored_value() {
    let (scenario, old_identifier) = check(
        r#"let e = mock.test.resource {
  name = 'e'
  comment = r.identifier
  parent = r.identifier
  directives { ignore_changes = [comment] }
}
"#,
        &["update test.resource.e"],
    );
    let current = scenario.current("e");
    let provider = scenario.json("mock-state.json");
    let attributes = &provider["states"][current["identifier"].as_str().unwrap()];
    let new_identifier = scenario.current("r")["attributes"]["identifier"].clone();
    assert_ne!(new_identifier, old_identifier);
    assert_eq!(attributes["comment"], old_identifier);
    assert_eq!(attributes["parent"], new_identifier);
}

#[test]
fn ignored_create_only_read_with_non_ignored_updatable_read_only_updates() {
    check(
        r#"let e = mock.test.resource {
  name = r.identifier
  comment = r.identifier
  directives { ignore_changes = [name] }
}
"#,
        &["update test.resource.e"],
    );
}

#[test]
fn ignored_updatable_read_with_non_ignored_create_only_read_replaces() {
    check(
        r#"let e = mock.test.resource {
  name = r.identifier
  comment = r.identifier
  directives { ignore_changes = [comment] }
}
"#,
        &["create test.resource.e", "delete test.resource.e"],
    );
}

#[test]
fn partially_ignored_map_with_another_reading_key_still_updates() {
    check(
        r#"let e = mock.test.resource {
  name = 'e'
  tags = { k = r.identifier, z = r.identifier }
  directives { ignore_changes = [tags['k']] }
}
"#,
        &["update test.resource.e"],
    );
}

#[test]
fn partially_ignored_map_with_only_the_ignored_key_reading_stays_unchanged() {
    check(
        r#"let e = mock.test.resource {
  name = 'e'
  tags = { k = r.identifier, z = 'z' }
  directives { ignore_changes = [tags['k']] }
}
"#,
        &[],
    );
}

#[test]
fn non_ignored_create_only_read_still_replaces() {
    check(
        r#"let e = mock.test.resource { name = r.identifier }
"#,
        &["create test.resource.e", "delete test.resource.e"],
    );
}

#[test]
fn ignored_read_stops_the_cascade_before_the_next_hop() {
    check(
        r#"let e = mock.test.resource {
  name = r.identifier
  directives { ignore_changes = [name] }
}
let f = mock.test.resource { name = 'f' comment = e.identifier }
"#,
        &[],
    );
}

#[test]
fn reader_of_ignored_name_updates_on_the_second_apply() {
    let scenario = Scenario::new(
        r#"let e = mock.test.resource {
  name = r.identifier
  directives { ignore_changes = [name] }
}
let f = mock.test.resource { name = 'f' comment = e.name }
"#,
    );
    scenario.apply();
    assert_eq!(
        scenario.mutations(),
        [
            "create test.resource.e",
            "create test.resource.f",
            "create test.resource.r",
        ],
    );
    assert_eq!(scenario.provider_attributes("r")["name"], "alpha");
    assert_eq!(scenario.provider_attributes("e")["name"], "alpha-id");
    assert_eq!(scenario.provider_attributes("f")["comment"], "alpha-id");

    scenario.producer("beta");
    scenario.apply();
    assert_eq!(
        scenario.mutations(),
        ["create test.resource.r", "delete test.resource.r"],
        "first apply must only replace r",
    );
    assert_eq!(scenario.provider_attributes("r")["name"], "beta");
    assert_eq!(scenario.provider_attributes("e")["name"], "alpha-id");
    assert_eq!(scenario.provider_attributes("f")["comment"], "alpha-id");

    // Readers receive the configured name even though e retains its original name.
    scenario.apply();
    assert_eq!(
        scenario.mutations(),
        ["update test.resource.f"],
        "second apply must only update f",
    );
    assert_eq!(scenario.provider_attributes("r")["name"], "beta");
    assert_eq!(scenario.provider_attributes("e")["name"], "alpha-id");
    assert_eq!(scenario.provider_attributes("f")["comment"], "beta-id");

    scenario.apply();
    assert!(
        scenario.mutations().is_empty(),
        "third apply must not mutate"
    );
    assert_eq!(scenario.provider_attributes("r")["name"], "beta");
    assert_eq!(scenario.provider_attributes("e")["name"], "alpha-id");
    assert_eq!(scenario.provider_attributes("f")["comment"], "beta-id");
}

#[test]
fn reader_of_ignored_comment_updates_on_the_first_apply() {
    let scenario = Scenario::new(
        r#"let d = mock.test.resource {
  name = 'd'
  comment = r.name
  directives { ignore_changes = [comment] }
}
let e = mock.test.resource { name = 'e' comment = d.comment }
"#,
    );
    scenario.apply();
    assert_eq!(
        scenario.mutations(),
        [
            "create test.resource.d",
            "create test.resource.e",
            "create test.resource.r",
        ],
    );
    assert_eq!(scenario.provider_attributes("r")["name"], "alpha");
    assert_eq!(scenario.provider_attributes("d")["comment"], "alpha");
    assert_eq!(scenario.provider_attributes("e")["comment"], "alpha");

    scenario.producer("beta");
    scenario.apply();
    assert_eq!(
        scenario.mutations(),
        [
            "create test.resource.r",
            "delete test.resource.r",
            "update test.resource.e",
        ],
        "first apply must replace r and update e once",
    );
    assert_eq!(scenario.provider_attributes("r")["name"], "beta");
    assert_eq!(scenario.provider_attributes("d")["comment"], "alpha");
    assert_eq!(scenario.provider_attributes("e")["comment"], "beta");

    scenario.apply();
    assert!(
        scenario.mutations().is_empty(),
        "second apply must not mutate"
    );
    assert_eq!(scenario.provider_attributes("r")["name"], "beta");
    assert_eq!(scenario.provider_attributes("d")["comment"], "alpha");
    assert_eq!(scenario.provider_attributes("e")["comment"], "beta");
}
