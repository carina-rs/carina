//! References must not recover former secret plaintext from an update (#4928).
//!
//! All configurations are directory fixtures: the producer, provider, backend,
//! and consumers live in separate files. Only the mock's own store may contain
//! the made-up secret; Carina's state, plans, and output must stay protected.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use carina_core::value::PERSISTED_SECRET_KEY;
use serde_json::{Value, json};
use tempfile::{NamedTempFile, TempDir};

const SECRET: &str = "EXAMPLEoldsecret";
const INITIAL_SCALAR: &str = r#"let r = mock.test.resource {
  name = 'r'
  comment = secret('EXAMPLEoldsecret')
  computed = 'a'
}
"#;
const UPDATED_SCALAR: &str = r#"let r = mock.test.resource {
  name = 'r'
  comment = 'n'
  computed = 'b'
  directives { ignore_changes = [comment] }
}
"#;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    home: PathBuf,
    mock_state: PathBuf,
    operation_log: PathBuf,
}

struct ApplyChild(Option<Child>);

impl Drop for ApplyChild {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Scenario {
    fn new(main: &str) -> Self {
        Self::with_consumers(main, "")
    }

    fn with_consumers(main: &str, consumers: &str) -> Self {
        let temp = tempfile::tempdir().expect("create temporary fixture");
        let project = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir(&project).expect("create project directory");
        fs::create_dir(&home).expect("create disposable home");
        let scenario = Self {
            project,
            home,
            mock_state: temp.path().join("mock-state.json"),
            operation_log: temp.path().join("operations.log"),
            _temp: temp,
        };
        scenario.write("providers.crn", "provider mock {}\n");
        scenario.write(
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        );
        scenario.write("main.crn", main);
        scenario.write("consumers.crn", consumers);
        let init = scenario.run(&["init", "."]);
        scenario.assert_no_plaintext(&[("init", &init)]);
        assert_success("init", &init);
        let initial = scenario.apply();
        scenario.assert_no_plaintext(&[("initial apply", &initial)]);
        assert_success("initial apply", &initial);
        fs::write(&scenario.operation_log, "").expect("clear initial operation log");
        scenario
    }

    fn write(&self, file: &str, source: &str) {
        fs::write(self.project.join(file), source).expect("write fixture file");
    }

    fn consumer(&self, reference: &str) {
        self.write(
            "consumers.crn",
            &format!("let c = mock.test.resource {{ name = 'c' comment = {reference} }}\n"),
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], environment: &[(&str, &str)]) -> Output {
        self.command(args, environment)
            .output()
            .expect("run carina")
    }

    fn command(&self, args: &[&str], environment: &[(&str, &str)]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        // Remove inherited test hooks only on this child, never on the test
        // process: these subprocess tests may run concurrently under nextest.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&self.project)
            .env("PWD", &self.project)
            .env("HOME", &self.home)
            .env("CARINA_TEST_HOME", &self.home)
            .env("CARINA_TRUST_RECORD_DIR", self.home.join(".carina/trust"))
            .env(
                "CARINA_PLUGIN_CACHE_DIR",
                self.home.join(".carina/plugin-cache"),
            )
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_OP_LOG", &self.operation_log)
            .envs(environment.iter().copied())
            .args(args);
        command
    }

    fn apply(&self) -> Output {
        self.run(&["apply", ".", "--auto-approve", "--parallelism=1"])
    }

    fn apply_with_description_change(&self, updated: bool, saved: bool) -> Output {
        let identifier = self.row("r")["current"]["identifier"]
            .as_str()
            .expect("provider object identifier")
            .to_owned();
        let mock_state = self.mock_state.clone();
        let trigger = if updated {
            "✓ Update mock.test.server_added_list r "
        } else {
            "Applying changes..."
        };
        let mut command = self.command(
            &[
                "apply",
                if saved { "p.json" } else { "." },
                "--auto-approve",
                "--parallelism=1",
            ],
            &[],
        );
        let child = ApplyChild(Some(
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn apply"),
        ));
        // Follow lock_release_failure_e2e's piped-output handshake. Keep the
        // child guard inside the scope so a panic reaps it before readers join.
        thread::scope(move |scope| {
            let mut child = child;
            let stdout = child
                .0
                .as_mut()
                .unwrap()
                .stdout
                .take()
                .expect("child stdout");
            let mut stderr = child
                .0
                .as_mut()
                .unwrap()
                .stderr
                .take()
                .expect("child stderr");
            let stdout_reader = scope.spawn(move || -> io::Result<(Vec<u8>, Option<Value>)> {
                let mut reader = BufReader::new(stdout);
                let mut captured = Vec::new();
                let mut line = String::new();
                let mut changed_from = None;
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 {
                        break;
                    }
                    captured.extend_from_slice(line.as_bytes());
                    if changed_from.is_none() && line.contains(trigger) {
                        // Refresh/drift verification has finished. For an
                        // update, its response is also complete, so it cannot
                        // overwrite this outside change with description=b.
                        let mut document: Value = serde_json::from_slice(&fs::read(&mock_state)?)
                            .map_err(io::Error::other)?;
                        let attributes = document["states"]
                            .get_mut(&identifier)
                            .ok_or_else(|| io::Error::other("mock source object missing"))?;
                        changed_from = Some(attributes["description"].clone());
                        attributes["description"] = json!("go");
                        let mut temporary = NamedTempFile::new_in(mock_state.parent().unwrap())?;
                        serde_json::to_writer_pretty(&mut temporary, &document)
                            .map_err(io::Error::other)?;
                        temporary.flush()?;
                        fs::rename(temporary.path(), &mock_state)?;
                    }
                }
                Ok((captured, changed_from))
            });
            let stderr_reader = scope.spawn(move || -> io::Result<Vec<u8>> {
                let mut captured = Vec::new();
                stderr.read_to_end(&mut captured)?;
                Ok(captured)
            });
            let deadline = Instant::now() + Duration::from_secs(60);
            let (status, timed_out) = loop {
                let process = child.0.as_mut().unwrap();
                if let Some(status) = process.try_wait().expect("poll apply") {
                    break (status, false);
                }
                // wall-clock-ok: hang guard only; stdout triggers the mock edit.
                if Instant::now() >= deadline {
                    let _ = process.kill();
                    break (process.wait().expect("reap timed-out apply"), true);
                }
                thread::sleep(Duration::from_millis(10));
            };
            drop(child.0.take());
            let stdout = stdout_reader.join();
            let stderr = stderr_reader.join();
            let (stdout, changed_from) = stdout
                .expect("join stdout writer")
                .expect("read stdout and edit mock");
            let stderr = stderr.expect("join stderr reader").expect("read stderr");
            let output = Output {
                status,
                stdout,
                stderr,
            };
            // wall-clock-ok: bounds a real apply subprocess hang, not execution speed.
            assert!(!timed_out, "apply timed out:\n{}", masked_output(&output));
            assert_eq!(
                changed_from,
                Some(json!(if updated { "b" } else { "a" })),
                "apply did not reach {trigger:?} after refresh/update:\n{}",
                masked_output(&output)
            );
            output
        })
    }

    fn preview(&self) -> Value {
        let plan = self.run(&["plan", ".", "--out", "p.json"]);
        let json_plan = self.run(&["plan", ".", "--json"]);
        self.assert_no_plaintext(&[("plan --out", &plan), ("plan --json", &json_plan)]);
        assert_success("plan --out", &plan);
        assert_success("plan --json", &json_plan);
        assert!(self.project.join("p.json").is_file(), "plan must be saved");
        serde_json::from_slice(&json_plan.stdout).expect("parse JSON plan")
    }

    fn assert_no_plaintext(&self, outputs: &[(&str, &Output)]) {
        for (label, output) in outputs {
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains(SECRET)
                    && !String::from_utf8_lossy(&output.stderr).contains(SECRET),
                "{label} exposed former secret plaintext:\n{}",
                masked_output(output),
            );
        }
        // Intentionally exclude mock_state: it models the provider's real
        // plaintext storage, including secrets retained by ignore_changes.
        for file in ["carina.state.json", "p.json"] {
            let path = self.project.join(file);
            if path.exists() {
                let text = fs::read_to_string(path).expect("read protected artifact");
                assert!(
                    !text.contains(SECRET),
                    "{file} contains former secret plaintext",
                );
            }
        }
    }

    fn audit_after_apply(&self, apply: &Output) {
        // Check all display surfaces even if apply failed or a subsequent plan
        // rejects a now-absent configured leaf. Those failures may not leak.
        let plan = self.run(&["plan", "."]);
        let json_plan = self.run(&["plan", ".", "--json"]);
        let show = self.run(&["state", "show", "."]);
        let json_show = self.run(&["state", "show", ".", "--json"]);
        self.assert_no_plaintext(&[
            ("apply", apply),
            ("subsequent plan", &plan),
            ("subsequent plan --json", &json_plan),
            ("state show", &show),
            ("state show --json", &json_show),
        ]);
        assert_success("state show", &show);
        assert_success("state show --json", &json_show);
    }

    fn state(&self) -> Value {
        read_json(&self.project.join("carina.state.json"))
    }

    fn row(&self, binding: &str) -> Value {
        self.state()["resources"]
            .as_array()
            .expect("state resources")
            .iter()
            .find(|row| row["binding"] == binding)
            .unwrap_or_else(|| panic!("missing state row for {binding}"))
            .clone()
    }

    fn attributes(&self, binding: &str) -> Value {
        self.row(binding)["current"]["attributes"].clone()
    }

    fn assert_initial_protection(&self, pointer: &str) {
        assert!(
            self.attributes("r")
                .pointer(pointer)
                .expect("initial protected leaf")[PERSISTED_SECRET_KEY]
                .is_string(),
            "the initial source leaf must have persisted secret protection",
        );
        assert!(
            fs::read_to_string(&self.mock_state)
                .expect("read mock state")
                .contains(SECRET),
            "the mock must really retain the old plaintext",
        );
    }

    fn edit_mock(&self, binding: &str, edit: impl FnOnce(&mut Value)) {
        let row = self.row(binding);
        let identifier = row["current"]["identifier"]
            .as_str()
            .expect("provider object identifier");
        let mut document = read_json(&self.mock_state);
        let attributes = document["states"]
            .get_mut(identifier)
            .expect("mock object for state row");
        edit(attributes);
        fs::write(
            &self.mock_state,
            serde_json::to_vec_pretty(&document).expect("serialize mock state"),
        )
        .expect("write out-of-band provider change");
    }

    fn mock_attributes(&self, binding: &str) -> Value {
        let row = self.row(binding);
        let identifier = row["current"]["identifier"]
            .as_str()
            .expect("provider object identifier");
        read_json(&self.mock_state)["states"][identifier].clone()
    }

    fn assert_updated(&self, binding: &str) {
        assert_eq!(self.mock_attributes(binding)["computed"], "b");
        let operations = fs::read_to_string(&self.operation_log).expect("read operation log");
        let expected = format!("update test.resource.{binding}");
        assert!(
            operations.lines().any(|line| line == expected),
            "the source must undergo a real provider update:\n{operations}",
        );
    }

    fn assert_consumer_absent(&self) {
        assert!(
            !self.state()["resources"]
                .as_array()
                .expect("state resources")
                .iter()
                .any(|row| row["binding"] == "c"),
            "failed apply must not persist the consumer",
        );
        assert!(
            !read_json(&self.mock_state)["states"]
                .as_object()
                .expect("mock objects")
                .values()
                .any(|attributes| attributes["name"] == "c"),
            "failed apply must not create the consumer at the provider",
        );
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read JSON file")).expect("parse JSON file")
}

fn masked_output(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
    .replace(SECRET, "<MASKED>")
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed ({}):\n{}",
        output.status,
        masked_output(output),
    );
}

fn planned_resource<'a>(plan: &'a Value, kind: &str, binding: &str) -> &'a Value {
    plan["plan"]["effects"]
        .as_array()
        .expect("plan effects")
        .iter()
        .filter_map(|effect| effect.get(kind))
        .map(|effect| {
            if kind == "Update" {
                &effect["to"]
            } else {
                effect
            }
        })
        .find(|resource| resource["id"]["identity"] == binding)
        .unwrap_or_else(|| panic!("missing {kind} for {binding}"))
}

fn assert_planned_comment(plan: &Value, kind: &str, binding: &str, expected: &str) {
    assert_eq!(
        planned_resource(plan, kind, binding)["attributes"]["comment"],
        json!({ "String": expected }),
        "plan must show the configured consumer value",
    );
}

fn scalar_reference(saved: bool) {
    let scenario = Scenario::new(INITIAL_SCALAR);
    scenario.assert_initial_protection("/comment");
    scenario.write("main.crn", UPDATED_SCALAR);
    scenario.consumer("r.comment");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    assert_planned_comment(&plan, "Create", "c", "n");

    let apply = if saved {
        scenario.run(&["apply", "p.json", "--auto-approve", "--parallelism=1"])
    } else {
        scenario.apply()
    };
    scenario.audit_after_apply(&apply);
    assert_success("consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(scenario.mock_attributes("r")["comment"], SECRET);
    assert_eq!(scenario.attributes("c")["comment"], "n");
}

#[test]
fn scalar_reference_after_update() {
    scalar_reference(false);
}

#[test]
fn saved_plan_scalar_reference_after_update() {
    scalar_reference(true);
}

#[test]
fn map_reference_after_update_keeps_unprotected_provider_sibling() {
    let scenario = Scenario::new(
        "let r = mock.test.resource { name = 'r' computed = 'a'\n\
         tags = { a = secret('EXAMPLEoldsecret') b = 'initial' } }\n",
    );
    scenario.assert_initial_protection("/tags/a");
    scenario.edit_mock("r", |attributes| {
        attributes["tags"]["b"] = json!("provider-current");
    });
    scenario.write(
        "main.crn",
        "let r = mock.test.resource { name = 'r' computed = 'b'\n\
         tags = { a = 'n' b = 'configured-sibling' }\n\
         directives { ignore_changes = [tags] } }\n",
    );
    scenario.write(
        "consumers.crn",
        "let c = mock.test.resource { name = 'c' comment = r.tags.a }\n\
         let sibling = mock.test.resource { name = 'sibling' comment = r.tags.b }\n",
    );
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    assert_planned_comment(&plan, "Create", "c", "n");
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("map consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(scenario.mock_attributes("r")["tags"]["a"], SECRET);
    assert_eq!(scenario.attributes("c")["comment"], "n");
    assert_eq!(
        scenario.attributes("sibling")["comment"],
        "provider-current",
        "protection on tags.a must not change provider authority for tags.b",
    );
}

#[test]
fn absent_protected_references_use_planned_fallback() {
    for (initial, updated, reference, protected, retained) in [
        (
            INITIAL_SCALAR,
            "let r = mock.test.resource { name = 'r' computed = 'b' }\n",
            "r.comment ?? 'fb'",
            "/comment",
            false,
        ),
        (
            "let r = mock.test.resource { name = 'r' computed = 'a'\n\
             tags = { a = secret('EXAMPLEoldsecret') b = 'public' } }\n",
            "let r = mock.test.resource { name = 'r' computed = 'b'\n\
             tags = { b = 'public' } directives { ignore_changes = [tags] } }\n",
            "r.tags.a ?? 'fb'",
            "/tags/a",
            true,
        ),
    ] {
        let scenario = Scenario::new(initial);
        scenario.assert_initial_protection(protected);
        scenario.write("main.crn", updated);
        scenario.consumer(reference);
        let plan = scenario.preview();
        planned_resource(&plan, "Update", "r");
        assert_planned_comment(&plan, "Create", "c", "fb");
        let apply = scenario.apply();
        scenario.audit_after_apply(&apply);
        assert_success(reference, &apply);
        scenario.assert_updated("r");
        assert_eq!(scenario.attributes("c")["comment"], "fb");
        if retained {
            assert!(
                scenario.mock_attributes("r").pointer(protected).unwrap() == SECRET,
                "ignore_changes must retain the former secret only at the provider",
            );
        }
    }
}

#[test]
fn whole_map_reference_omits_absent_protected_key_and_keeps_provider_sibling() {
    let scenario = Scenario::new(
        "let r = mock.test.resource { name = 'r' computed = 'a'\n\
         tags = { a = secret('EXAMPLEoldsecret') b = 'initial' } }\n",
    );
    scenario.assert_initial_protection("/tags/a");
    scenario.edit_mock("r", |attributes| {
        attributes["tags"]["b"] = json!("provider-current");
    });
    scenario.write(
        "main.crn",
        "let r = mock.test.resource { name = 'r' computed = 'b'\n\
         tags = { b = 'configured-sibling' } directives { ignore_changes = [tags] } }\n",
    );
    scenario.write(
        "consumers.crn",
        "let c = mock.test.resource { name = 'c' tags = r.tags }\n",
    );
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    let planned_tags = planned_resource(&plan, "Create", "c")["attributes"]["tags"]["Map"]
        .as_object()
        .expect("plan must show the referenced map");
    assert_eq!(planned_tags.len(), 1);
    assert!(planned_tags.contains_key("b"));
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("whole-map consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(scenario.mock_attributes("r")["tags"]["a"], SECRET);
    assert_eq!(
        scenario.attributes("c")["tags"],
        json!({"b": "provider-current"})
    );
}

#[test]
fn whole_list_reference_uses_configured_list_after_update() {
    let scenario = Scenario::new(
        "let r = mock.test.resource { name = 'r' computed = 'a'\n\
         rules = [{ action = secret('EXAMPLEoldsecret') }, { action = 'provider-sibling' }] }\n",
    );
    scenario.assert_initial_protection("/rules/0/action");
    scenario.write(
        "main.crn",
        "let r = mock.test.resource { name = 'r' computed = 'b'\n\
         rules = [{ action = 'n' }, { action = 'configured-sibling' }]\n\
         directives { ignore_changes = [rules] } }\n",
    );
    scenario.write(
        "consumers.crn",
        "let c = mock.test.resource { name = 'c' rules = r.rules }\n",
    );
    let plan = scenario.preview();
    assert_eq!(
        planned_resource(&plan, "Create", "c")["attributes"]["rules"],
        planned_resource(&plan, "Update", "r")["attributes"]["rules"],
        "plan must show the configured list for the consumer",
    );
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("whole-list consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(scenario.mock_attributes("r")["rules"][0]["action"], SECRET);
    assert_eq!(
        scenario.attributes("c")["rules"],
        json!([{ "action": "n" }, { "action": "configured-sibling" }]),
    );
}

fn list_reference(reverse: bool) {
    let scenario = Scenario::new(
        "let r = mock.test.resource { name = 'r' computed = 'a'\n\
         rules = [\n\
           { action = secret('EXAMPLEoldsecret') conditions = [{ value = 'first' }] },\n\
           { action = secret('EXAMPLEoldsecret-second') conditions = [{ value = 'second' }] }\n\
         ] }\n",
    );
    scenario.assert_initial_protection("/rules/0/action");
    scenario.assert_initial_protection("/rules/1/action");
    if reverse {
        scenario.edit_mock("r", |attributes| {
            attributes["rules"]
                .as_array_mut()
                .expect("provider rules")
                .reverse();
        });
    }
    scenario.write(
        "main.crn",
        "let r = mock.test.resource { name = 'r' computed = 'b'\n\
         rules = [\n\
           { action = 'n' conditions = [{ value = 'first' }] },\n\
           { action = 'other-public' conditions = [{ value = 'second' }] }\n\
         ]\n\
         directives { ignore_changes = [rules] } }\n",
    );
    scenario.consumer("r.rules[0].action");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    assert_planned_comment(&plan, "Create", "c", "n");
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("list consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(
        scenario.mock_attributes("r")["rules"][0]["conditions"][0]["value"],
        if reverse { "second" } else { "first" },
        "ignore_changes must preserve the provider's actual list order",
    );
    assert_eq!(scenario.attributes("c")["comment"], "n");
}

#[test]
fn list_reference_after_update() {
    list_reference(false);
}

#[test]
fn reordered_list_reference_after_update() {
    list_reference(true);
}

#[test]
fn dropped_keyed_list_secret_is_not_copied_to_consumer_state() {
    let scenario = Scenario::new(
        "let r = mock.test.keyed_partial_update_list { name = 'r' description = 'a'\n\
         target_group_attributes = [\n\
           { key = 'a' value = secret('EXAMPLEoldsecret') },\n\
           { key = 'b' value = 'before' }\n\
         ] }\n",
    );
    scenario.assert_initial_protection("/target_group_attributes/0/value");
    scenario.write(
        "main.crn",
        "let r = mock.test.keyed_partial_update_list { name = 'r' description = 'b'\n\
         target_group_attributes = [{ key = 'b' value = 'pub' }] }\n",
    );
    scenario.consumer("r.target_group_attributes[0].value");

    // carina#4469 leaks the released value in r's apply screen and its own
    // state row when b also changes. Limit this regression to c's entire
    // persisted row, including its configured comment value.
    let apply = scenario.apply();
    assert_success("keyed partial update", &apply);
    let consumer = scenario.row("c");
    assert!(
        !consumer.to_string().contains(SECRET),
        "consumer state row must not contain former secret plaintext",
    );
    let provider = scenario.mock_attributes("r");
    assert_eq!(provider["description"], "b");
    assert_eq!(provider["target_group_attributes"][0]["key"], "a");
    assert_eq!(provider["target_group_attributes"][0]["value"], SECRET);
    assert_eq!(provider["target_group_attributes"][1]["key"], "b");
    assert_eq!(provider["target_group_attributes"][1]["value"], "pub");
    assert_eq!(consumer["current"]["attributes"]["comment"], "pub");
}

#[test]
fn fully_written_formerly_secret_list_keeps_provider_added_elements() {
    let scenario = Scenario::new(
        "let r = mock.test.server_added_list { name = 'r' description = 'a'\n\
         target_group_attributes = [{ key = 'authored' value = secret('EXAMPLEoldsecret') }] }\n",
    );
    scenario.assert_initial_protection("/target_group_attributes/0/value");
    scenario.write(
        "main.crn",
        "let r = mock.test.server_added_list { name = 'r' description = 'b'\n\
         target_group_attributes = [{ key = 'authored' value = 'n' }] }\n",
    );
    scenario.write(
        "consumers.crn",
        "let c = mock.test.resource { name = 'c' comment = r.target_group_attributes[0].value }\n\
         let added = mock.test.resource { name = 'added' comment = r.target_group_attributes[1].value }\n",
    );
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    assert_planned_comment(&plan, "Create", "c", "n");
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("fully written list consumer apply", &apply);
    assert_eq!(scenario.attributes("c")["comment"], "n");
    assert_eq!(scenario.attributes("added")["comment"], "lb_cookie");
    assert_eq!(
        scenario.mock_attributes("r")["target_group_attributes"][1]["value"],
        "lb_cookie",
    );
}

#[test]
fn unsent_unignored_secret_list_keeps_provider_added_elements() {
    let scenario = Scenario::new(
        "let r = mock.test.server_added_list { name = 'r' description = 'a'\n\
         target_group_attributes = [{ key = 'authored' value = secret('EXAMPLEoldsecret') }] }\n",
    );
    scenario.assert_initial_protection("/target_group_attributes/0/value");
    scenario.write(
        "main.crn",
        "let r = mock.test.server_added_list { name = 'r' description = 'b'\n\
         target_group_attributes = [{ key = 'authored' value = secret('EXAMPLEoldsecret') }] }\n",
    );
    scenario.consumer("r.target_group_attributes[1].value");
    let plan = scenario.preview();
    let update = plan["plan"]["effects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|effect| effect.get("Update"))
        .find(|update| update["to"]["id"]["identity"] == "r")
        .expect("source update");
    assert_eq!(update["changed_attributes"], json!(["description"]));
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("unsent secret list consumer apply", &apply);
    assert_eq!(scenario.attributes("r")["description"], "b");
    assert_eq!(scenario.attributes("c")["comment"], "lb_cookie");
    assert_eq!(
        scenario.mock_attributes("r")["target_group_attributes"][0]["value"],
        SECRET,
    );
    assert_eq!(
        scenario.mock_attributes("r")["target_group_attributes"][1]["value"],
        "lb_cookie",
    );
}

fn absent_configured_leaf(initial: &str, updated: &str, reference: &str, pointer: &str) {
    let scenario = Scenario::new(initial);
    scenario.assert_initial_protection(pointer);
    scenario.write("main.crn", updated);
    scenario.consumer(reference);
    // Planning must keep this read pending until r's update has completed,
    // without recovering the provider's retained secret into the saved plan.
    let saved = scenario.run(&["plan", ".", "--out", "p.json"]);
    scenario.assert_no_plaintext(&[("missing-leaf plan --out", &saved)]);
    assert_success("missing-leaf plan --out", &saved);
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_eq!(apply.status.code(), Some(1), "{}", masked_output(&apply));
    scenario.assert_consumer_absent();
    assert_eq!(scenario.attributes("r")["computed"], "b");
    assert!(
        !scenario.project.join("carina.state.lock").exists(),
        "failed consumer resolution must release the state lock",
    );
    let attribute = pointer.trim_start_matches('/').split('/').next().unwrap();
    let diagnostic = format!(
        "attribute `comment` cannot use `{reference}`: `r.{attribute}` held a secret in the last apply and the provider may still hold it, \
         and the configuration of `r` gives no value at this path. Write the value in the configuration of `r`, \
         or remove this reference."
    );
    assert!(
        masked_output(&apply).contains(&diagnostic),
        "missing protected-reference diagnostic:\n{}",
        masked_output(&apply),
    );
    assert!(!masked_output(&apply).contains("has not been published yet"));
    // This plan checks that the source's saved update remains usable. Plan
    // takes no lock; lock release is checked by the lock-file assertion above.
    let following_plan = scenario.run(&["plan", "."]);
    scenario.assert_no_plaintext(&[("plan after failed consumer", &following_plan)]);
    assert_success("plan after failed consumer", &following_plan);
}

#[test]
fn absent_configured_map_key_rejects_consumer() {
    absent_configured_leaf(
        "let r = mock.test.resource { name = 'r' computed = 'a'\n\
         tags = { a = secret('EXAMPLEoldsecret') b = 'public' } }\n",
        "let r = mock.test.resource { name = 'r' computed = 'b'\n\
         tags = { b = 'public' } directives { ignore_changes = [tags] } }\n",
        "r.tags.a",
        "/tags/a",
    );
}

#[test]
fn absent_configured_key_through_wait_names_target_resource() {
    absent_configured_leaf(
        "let r = mock.test.resource { name = 'r' computed = 'a'\n\
         tags = { a = secret('EXAMPLEoldsecret') b = 'public' } }\n",
        "let r = mock.test.resource { name = 'r' computed = 'b'\n\
         tags = { b = 'public' } directives { ignore_changes = [tags] } }\n\
         let w = wait r { until = r.computed == 'b' timeout = 5s }\n",
        "w.tags.a",
        "/tags/a",
    );
}

#[test]
fn absent_configured_list_field_rejects_consumer() {
    // Index 1 was public: the diagnostic describes the containing list's
    // protection without claiming this particular element held a secret.
    for reference in ["r.rules[0].action", "r.rules[1].action"] {
        absent_configured_leaf(
            "let r = mock.test.resource { name = 'r' computed = 'a'\n\
             rules = [\n\
               { action = secret('EXAMPLEoldsecret') conditions = [{ value = 'one' }] },\n\
               { action = 'public' conditions = [{ value = 'two' }] }\n\
             ] }\n",
            "let r = mock.test.resource { name = 'r' computed = 'b'\n\
             rules = [{ conditions = [{ value = 'one' }] }, { conditions = [{ value = 'two' }] }]\n\
             directives { ignore_changes = [rules] } }\n",
            reference,
            "/rules/0/action",
        );
    }
}

#[test]
fn chained_references_after_update() {
    let scenario = Scenario::new(INITIAL_SCALAR);
    scenario.write("main.crn", UPDATED_SCALAR);
    scenario.write(
        "consumers.crn",
        "let c = mock.test.resource { name = 'c' comment = r.comment }\n\
         let d = mock.test.resource { name = 'd' comment = c.comment }\n",
    );
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    for binding in ["c", "d"] {
        assert_planned_comment(&plan, "Create", binding, "n");
    }
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("chained consumer apply", &apply);
    scenario.assert_updated("r");
    for binding in ["c", "d"] {
        assert_eq!(scenario.attributes(binding)["comment"], "n");
    }
}

#[test]
fn module_argument_reference_after_update_uses_configured_value() {
    let scenario = Scenario::new(INITIAL_SCALAR);
    scenario.assert_initial_protection("/comment");
    scenario.write("main.crn", UPDATED_SCALAR);
    fs::create_dir(scenario.project.join("module")).expect("create consumer module");
    scenario.write(
        "module/main.crn",
        "arguments { value: String }\n\
         let c = mock.test.resource { name = 'c' comment = value }\n",
    );
    scenario.write(
        "consumers.crn",
        "let consumer = use { source = './module' }\n\
         let instance = consumer { value = r.comment }\n",
    );
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    let consumer = plan["plan"]["effects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|effect| effect.get("Create"))
        .find(|resource| resource["binding"] == "instance.c")
        .expect("module's consumer resource");
    assert_eq!(consumer["attributes"]["comment"], json!({"String": "n"}));
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("module argument consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(scenario.attributes("instance.c")["comment"], "n");
    assert_eq!(scenario.mock_attributes("r")["comment"], SECRET);
}

#[test]
fn existing_consumer_updated_after_source_update() {
    let scenario = Scenario::with_consumers(
        INITIAL_SCALAR,
        "let c = mock.test.resource { name = 'c' comment = 'x' }\n",
    );
    assert_eq!(scenario.attributes("c")["comment"], "x");
    let original_identifier = scenario.row("c")["current"]["identifier"].clone();
    scenario.write("main.crn", UPDATED_SCALAR);
    scenario.consumer("r.comment");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    assert_planned_comment(&plan, "Update", "c", "n");
    // Scenario::apply uses --parallelism=1, which is required for this bug to
    // reproduce: r's post-update binding must be recorded before c resolves.
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("existing consumer update", &apply);
    scenario.assert_updated("r");
    assert_eq!(
        scenario.row("c")["current"]["identifier"],
        original_identifier,
        "c must be updated in place",
    );
    assert_eq!(scenario.attributes("c")["comment"], "n");
}

#[test]
fn failed_source_update_does_not_create_consumer() {
    let scenario = Scenario::new(INITIAL_SCALAR);
    scenario.write("main.crn", UPDATED_SCALAR);
    scenario.consumer("r.comment");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    assert_planned_comment(&plan, "Create", "c", "n");
    let apply = scenario.run_with_env(
        &["apply", ".", "--auto-approve", "--parallelism=1"],
        &[("CARINA_MOCK_UPDATE_FAIL_FOR", "test.resource.r")],
    );
    scenario.audit_after_apply(&apply);
    assert_eq!(apply.status.code(), Some(1), "{}", masked_output(&apply));
    assert!(
        masked_output(&apply).contains("CARINA_MOCK_UPDATE_FAIL_FOR"),
        "the failure must come from the source update hook",
    );
    assert_eq!(scenario.mock_attributes("r")["computed"], "a");
    scenario.assert_consumer_absent();
}

#[test]
fn replacement_uses_configured_value_and_new_identifier() {
    let scenario = Scenario::new(INITIAL_SCALAR);
    let old_identifier = scenario.row("r")["current"]["identifier"].clone();
    // test.resource.name is create_only; changing it forces replacement.
    scenario.write(
        "main.crn",
        &UPDATED_SCALAR.replace("name = 'r'", "name = 'replacement'"),
    );
    scenario.write(
        "consumers.crn",
        "let c = mock.test.resource { name = 'c' comment = r.comment\n\
         tags = { identifier = r.identifier } }\n",
    );
    let plan = scenario.preview();
    assert_planned_comment(&plan, "Create", "c", "n");
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("replacement consumer apply", &apply);
    assert_ne!(scenario.row("r")["current"]["identifier"], old_identifier);
    assert_eq!(scenario.attributes("r")["identifier"], "replacement-id");
    assert_eq!(scenario.attributes("c")["comment"], "n");
    assert_eq!(
        scenario.attributes("c")["tags"]["identifier"],
        "replacement-id"
    );
}

#[test]
fn provider_only_identifier_after_update_uses_current_provider_value() {
    let scenario = Scenario::new(INITIAL_SCALAR);
    assert_eq!(scenario.attributes("r")["identifier"], "r-id");
    scenario.edit_mock("r", |attributes| {
        // UPDATE_RESULT_IDENTIFIER changes the opaque object handle, not the
        // provider-populated DSL attribute. Change that output in the store.
        attributes["identifier"] = json!("provider-current-id");
    });
    scenario.write("main.crn", UPDATED_SCALAR);
    scenario.consumer("r.identifier");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    let apply = scenario.run_with_env(
        &["apply", ".", "--auto-approve", "--parallelism=1"],
        &[("CARINA_MOCK_UPDATE_RESULT_IDENTIFIER", "new-object-handle")],
    );
    scenario.audit_after_apply(&apply);
    assert_success("provider-only output apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(
        scenario.row("r")["current"]["identifier"],
        "new-object-handle"
    );
    assert_eq!(
        scenario.attributes("r")["identifier"],
        "provider-current-id"
    );
    assert_eq!(scenario.attributes("c")["comment"], "provider-current-id");
}

#[test]
fn ignore_changes_without_secrets_keeps_provider_value() {
    let scenario =
        Scenario::new(&INITIAL_SCALAR.replace("secret('EXAMPLEoldsecret')", "'initial'"));
    scenario.edit_mock("r", |attributes| {
        attributes["comment"] = json!("provider-current");
    });
    scenario.write("main.crn", UPDATED_SCALAR);
    scenario.consumer("r.comment");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("nonsecret ignored consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(scenario.attributes("c")["comment"], "provider-current");
}

fn wait_alias(protected: bool) {
    let initial = if protected {
        INITIAL_SCALAR.to_owned()
    } else {
        INITIAL_SCALAR.replace("secret('EXAMPLEoldsecret')", "'initial'")
    };
    let scenario = Scenario::new(&initial);
    if protected {
        scenario.assert_initial_protection("/comment");
    } else {
        scenario.edit_mock("r", |attributes| {
            attributes["comment"] = json!("provider-current");
        });
    }
    scenario.write(
        "main.crn",
        &format!("{UPDATED_SCALAR}\nlet w = wait r {{ until = r.computed == 'b' timeout = 5s }}\n"),
    );
    scenario.consumer("w.comment");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("wait alias consumer apply", &apply);
    scenario.assert_updated("r");
    assert_eq!(
        scenario.attributes("c")["comment"],
        if protected { "n" } else { "provider-current" },
    );
}

#[test]
fn wait_alias_after_update_uses_configured_protected_value() {
    wait_alias(true);
}

#[test]
fn wait_alias_without_secrets_keeps_provider_value() {
    wait_alias(false);
}

fn wait_alias_keeps_provider_added_list_element(updated: bool, saved: bool) {
    let initial = "let r = mock.test.server_added_list { name = 'r' description = 'a'\n\
                   target_group_attributes = [{ key = 'a' value = secret('EXAMPLEoldsecret') }] }\n";
    let scenario = Scenario::new(initial);
    scenario.assert_initial_protection("/target_group_attributes/0/value");
    let provider = scenario.mock_attributes("r");
    assert_eq!(
        provider["target_group_attributes"][1]["key"],
        "stickiness.type"
    );
    let expected = provider["target_group_attributes"][1]["value"].clone();
    assert_eq!(expected, "lb_cookie");
    let source = if updated {
        initial.replace("description = 'a'", "description = 'b'")
    } else {
        initial.to_owned()
    };
    scenario.write(
        "main.crn",
        // The condition is false during planning. The DSL has no interval
        // override, so allow time for the default five-second poll interval.
        &format!("{source}\nlet w = wait r {{ until = r.description == 'go' timeout = 15s }}\n"),
    );
    scenario.consumer("w.target_group_attributes[1].value");
    let plan = scenario.preview();
    planned_resource(&plan, "Create", "c");
    planned_resource(&plan, "Wait", "w");
    planned_resource(&read_json(&scenario.project.join("p.json")), "Wait", "w");
    let update = plan["plan"]["effects"]
        .as_array()
        .expect("plan effects")
        .iter()
        .filter_map(|effect| effect.get("Update"))
        .find(|update| update["to"]["id"]["identity"] == "r");
    if updated {
        assert_eq!(
            update.expect("source update")["changed_attributes"],
            json!(["description"]),
            "the secret-bearing list must remain unsent",
        );
    } else {
        assert!(update.is_none(), "the source must remain unchanged");
    }
    let apply = scenario.apply_with_description_change(updated, saved);
    scenario.audit_after_apply(&apply);
    assert_success("provider-added list element through wait", &apply);
    assert!(
        String::from_utf8_lossy(&apply.stdout).contains("✓ Wait w "),
        "apply must execute the Wait effect:\n{}",
        masked_output(&apply),
    );
    let consumer = scenario.row("c");
    assert_eq!(consumer["current"]["attributes"]["comment"], expected);
    assert!(
        !consumer.to_string().contains(SECRET),
        "the consumer's entire state row must stay free of secret plaintext",
    );
    let operations = fs::read_to_string(&scenario.operation_log).expect("read operation log");
    assert_eq!(
        operations
            .lines()
            .any(|line| line == "update test.server_added_list.r"),
        updated,
        "the source must only be updated in the description-change case",
    );
    assert_eq!(scenario.mock_attributes("r")["description"], "go");
    assert_eq!(
        scenario.mock_attributes("r")["target_group_attributes"][0]["value"],
        SECRET,
    );
}

#[test]
fn unchanged_secret_list_wait_keeps_provider_added_element() {
    wait_alias_keeps_provider_added_list_element(false, false);
}

#[test]
fn saved_plan_unchanged_secret_list_wait_keeps_provider_added_element() {
    wait_alias_keeps_provider_added_list_element(false, true);
}

#[test]
fn updated_secret_list_wait_keeps_provider_added_element() {
    wait_alias_keeps_provider_added_list_element(true, false);
}

#[test]
fn saved_plan_updated_secret_list_wait_keeps_provider_added_element() {
    wait_alias_keeps_provider_added_list_element(true, true);
}

#[test]
fn partial_update_does_not_copy_plaintext_to_consumer() {
    let scenario = Scenario::new(INITIAL_SCALAR);
    scenario.write("main.crn", UPDATED_SCALAR);
    scenario.consumer("r.comment");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "r");
    assert_planned_comment(&plan, "Create", "c", "n");
    let apply = scenario.run_with_env(
        &["apply", ".", "--auto-approve", "--parallelism=1"],
        &[
            ("CARINA_MOCK_PARTIAL_UPDATE_FOR", "test.resource.r"),
            ("CARINA_MOCK_PARTIAL_UPDATE_MISSING", "computed"),
        ],
    );
    // Partial-update exit status is not the contract here. The readable comment
    // still allows c to be created with the configured value.
    assert_eq!(
        scenario.row("r")["current"]["partial_read"]["missing_attributes"],
        json!(["computed"]),
        "the source must have reached the partial-update path",
    );
    assert_eq!(scenario.mock_attributes("r")["comment"], SECRET);
    let operations = fs::read_to_string(&scenario.operation_log).expect("read operation log");
    assert!(
        operations
            .lines()
            .any(|line| line == "update test.resource.r")
    );
    scenario.audit_after_apply(&apply);
    assert_eq!(scenario.attributes("c")["comment"], "n");
}

#[test]
fn moved_source_update_uses_protection_from_old_identity() {
    let scenario = Scenario::new(INITIAL_SCALAR);
    scenario.assert_initial_protection("/comment");
    assert_eq!(scenario.row("r")["identity"], "r");
    let original_identifier = scenario.row("r")["current"]["identifier"].clone();
    scenario.write(
        "main.crn",
        &format!(
            "{}\nmoved {{ from = mock.test.resource 'r' to = mock.test.resource 'renamed' }}\n",
            UPDATED_SCALAR.replace("let r =", "let renamed ="),
        ),
    );
    scenario.consumer("renamed.comment");
    let plan = scenario.preview();
    planned_resource(&plan, "Update", "renamed");
    assert_planned_comment(&plan, "Create", "c", "n");
    assert_eq!(
        scenario.row("r")["identity"],
        "r",
        "planning must leave secret protection under the original identity",
    );
    let apply = scenario.apply();
    scenario.audit_after_apply(&apply);
    assert_success("moved source consumer apply", &apply);
    scenario.assert_updated("renamed");
    assert_eq!(scenario.row("renamed")["identity"], "renamed");
    assert_eq!(
        scenario.row("renamed")["current"]["identifier"],
        original_identifier,
        "moving and updating must retain the provider object",
    );
    assert_eq!(scenario.attributes("c")["comment"], "n");
}
