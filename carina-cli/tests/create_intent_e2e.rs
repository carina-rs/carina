//! A create must have a durable intent before the provider is called.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

struct Project(TempDir);

impl Project {
    fn new() -> Self {
        let project = Self(tempfile::tempdir().unwrap());
        fs::create_dir(project.0.path().join("state")).unwrap();
        project.write(
            "provider mock {}\nlet tracked = mock.test.resource { name_prefix = \"intent-\" }\n",
        );
        fs::write(
            project.0.path().join("backend.crn"),
            "backend local { path = \"state/carina.state.json\" }\n",
        )
        .unwrap();
        let output = project.command().args(["init", "."]).output().unwrap();
        assert!(output.status.success(), "{}", text(&output));
        project
    }

    fn write(&self, source: &str) {
        fs::write(self.0.path().join("main.crn"), source).unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(self.0.path())
            .env("PWD", self.0.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", self.0.path().join("mock.json"));
        command
    }

    fn state(&self) -> Value {
        let path = self.0.path().join("state/carina.state.json");
        let bytes = fs::read(&path).unwrap_or_else(|error| {
            panic!(
                "create was dispatched without durable state at {}: {error}",
                path.display()
            )
        });
        serde_json::from_slice(&bytes).unwrap()
    }

    fn delayed(&self, source: &str, unlocked: bool) -> Running {
        let running = self.delayed_resource(source, unlocked, "test.resource", "tracked", &[]);
        self.intent_at_entry();
        running
    }

    fn delayed_resource(
        &self,
        source: &str,
        unlocked: bool,
        resource_type: &str,
        identity: &str,
        controls: &[(&str, &str)],
    ) -> Running {
        let mut command = self.command();
        command.args(["apply", source, "--auto-approve"]);
        if unlocked {
            command.arg("--lock=false");
        }
        command
            .envs(controls.iter().copied())
            .env("CARINA_MOCK_CREATE_DELAY_MS", "60000")
            .env(
                "CARINA_MOCK_CREATE_DELAY_MS_FOR",
                format!("{resource_type}.{identity}"),
            )
            .env("CARINA_MOCK_CREATE_READY_PATH", self.0.path().join("ready"))
            .env(
                "CARINA_MOCK_CREATE_ENTRY_STATE_PATH",
                self.0.path().join("state/carina.state.json"),
            )
            .env(
                "CARINA_MOCK_CREATE_ENTRY_SNAPSHOT_PATH",
                self.0.path().join("create-entry-state.json"),
            )
            .env(
                "CARINA_MOCK_CREATE_RELEASE_PATH",
                self.0.path().join("release"),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                fs::File::create(self.0.path().join("stderr")).unwrap(),
            ));
        let mut running = Running(command.spawn().unwrap());
        wait_until(|| {
            assert!(
                running.0.try_wait().unwrap().is_none(),
                "apply exited before dispatch: {}",
                fs::read_to_string(self.0.path().join("stderr")).unwrap()
            );
            self.0.path().join("ready").exists()
        });
        self.intent_at_entry_for(identity);
        running
    }

    fn intent(&self) -> Value {
        Self::assert_prefixed_intent(Self::assert_intent(self.state(), "tracked"))
    }

    fn intent_at_entry(&self) -> Value {
        Self::assert_prefixed_intent(self.intent_at_entry_for("tracked"))
    }

    fn intent_at_entry_for(&self, identity: &str) -> Value {
        let bytes = fs::read(self.0.path().join("create-entry-state.json"))
            .expect("mock must snapshot state before signalling ready");
        Self::assert_intent(serde_json::from_slice(&bytes).unwrap(), identity)
    }

    fn assert_intent(state: Value, identity: &str) -> Value {
        assert_eq!(state["version"], 23, "captured create state: {state:#}");
        let rows = state["resources"].as_array().unwrap();
        let row = rows
            .iter()
            .find(|row| row["identity"] == identity)
            .expect("dispatched create must already have a state row");
        assert_eq!(
            row["current"]["kind"], "create_outcome_unknown",
            "{state:#}"
        );
        assert!(
            row["current"]["started_at"]
                .as_str()
                .is_some_and(|value| !value.is_empty())
        );
        assert!(row["current"]["issued_names"].is_object(), "{state:#}");
        row.clone()
    }

    fn assert_prefixed_intent(row: Value) -> Value {
        assert!(
            row["current"]["issued_names"]["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("intent-")),
            "{row:#}"
        );
        row
    }

    fn release(&self) {
        fs::write(self.0.path().join("release"), "release").unwrap();
    }
}

struct Running(Child);

impl Running {
    fn wait(&mut self) -> std::process::ExitStatus {
        let mut status = None;
        wait_until(|| {
            status = self.0.try_wait().unwrap();
            status.is_some()
        });
        status.unwrap()
    }

    fn signal(&self, signal: i32) {
        // SAFETY: this is the live child owned by the test.
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, signal) }, 0);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        // wall-clock-ok: hang guard for a real child-process handshake.
        assert!(Instant::now() < deadline, "child handshake timed out");
        thread::sleep(Duration::from_millis(10));
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn create_intent_is_durable_at_provider_entry() {
    let project = Project::new();
    let mut child = project.delayed(".", false);
    project.intent();
    project.release();
    assert!(child.wait().success());
    assert_eq!(
        project.state()["resources"][0]["current"]["kind"],
        "applied"
    );
}

#[test]
fn create_intent_runtime_synthesized_child_is_durable_at_provider_entry() {
    let project = Project::new();
    project.write(
        r#"provider mock {}
let producer = mock.test.deferred_source { name = "producer" }
let children = for item in producer.generated_strings {
  mock.test.resource { name = "intent-${item}" }
}
"#,
    );
    let output = project
        .command()
        .args(["plan", ".", "--out", "plan.json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let plan: Value =
        serde_json::from_slice(&fs::read(project.0.path().join("plan.json")).unwrap()).unwrap();
    assert!(
        plan["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| effect.get("DeferredCreate").is_some()),
        "the child must be synthesized from the apply-time list: {plan:#}"
    );

    let mut child = project.delayed_resource(
        ".",
        false,
        "test.resource",
        "children.child",
        &[("CARINA_MOCK_GENERATED_STRINGS", r#"["child"]"#)],
    );
    let at_entry = project.intent_at_entry_for("children.child");
    // Explicit names record an empty map; the issued_names field must still be
    // present alongside started_at before this synthesized child's create.
    assert_eq!(at_entry["current"]["issued_names"], serde_json::json!({}));
    let durable = Project::assert_intent(project.state(), "children.child");
    assert_eq!(at_entry["current"], durable["current"]);
    project.release();
    assert!(child.wait().success());
    let state = project.state();
    let row = state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == "children.child")
        .unwrap();
    assert_eq!(row["current"]["kind"], "applied", "{state:#}");
}

#[test]
fn create_intent_runtime_replacement_old_identifier_survives_intent_write() {
    let project = Project::new();
    project.write(
        r#"provider mock {}
for item in ["child"] {
  mock.test.creation_constrained {
    name = item
    generation = 1
    directives { create_before_destroy = true }
  }
}
"#,
    );
    let output = project
        .command()
        .args(["apply", ".", "--auto-approve"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let initial = project.state();
    let rows = initial["resources"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{initial:#}");
    let old = &rows[0];
    assert!(old.get("binding").is_none_or(Value::is_null), "{old:#}");
    assert_eq!(old["current"]["kind"], "applied", "{old:#}");
    assert!(
        old["deposed"].as_array().is_none_or(Vec::is_empty),
        "{old:#}"
    );
    let identity = old["identity"].as_str().unwrap();
    let old_identifier = old["current"]["identifier"].as_str().unwrap();

    // Like issue_4283's unbound runtime writeback fixture, the old
    // row cannot be absorbed by the planner's binding-based DeferredReplace
    // matching, so only runtime admission can associate this Delete and Create.
    // The fixed create-only generation keeps the anonymous child address stable.
    // This built-in Coexisting schema permits the explicitly requested
    // create-before-destroy order without an apply-time name_prefix.
    project.write(
        r#"provider mock {}
let producer = mock.test.deferred_source { name = "producer" }
for item in producer.generated_strings {
  mock.test.creation_constrained {
    name = item
    generation = 1
    directives { create_before_destroy = true }
  }
}
"#,
    );
    let output = project
        .command()
        .args(["plan", ".", "--out", "runtime.plan.json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let plan: Value =
        serde_json::from_slice(&fs::read(project.0.path().join("runtime.plan.json")).unwrap())
            .unwrap();
    let effects = plan["plan"]["effects"].as_array().unwrap();
    assert_eq!(
        effects
            .iter()
            .filter(|effect| effect.get("DeferredCreate").is_some())
            .count(),
        1,
        "the child must be synthesized from the apply-time list: {plan:#}"
    );
    assert!(
        effects
            .iter()
            .all(|effect| effect.get("DeferredReplace").is_none()),
        "the replacement association must be discovered at runtime: {plan:#}"
    );
    assert!(
        effects.iter().any(|effect| {
            effect["Delete"]["id"]["identity"] == identity
                && effect["Delete"]["identifier"] == old_identifier
        }),
        "the old current must have an ordinary planned Delete: {plan:#}"
    );

    let mut child = project.delayed_resource(
        ".",
        true,
        "test.creation_constrained",
        identity,
        &[("CARINA_MOCK_GENERATED_STRINGS", r#"["child"]"#)],
    );
    let captured_bytes = fs::read(project.0.path().join("create-entry-state.json")).unwrap();
    let captured: Value = serde_json::from_slice(&captured_bytes).unwrap();
    let at_entry = Project::assert_intent(captured.clone(), identity);
    let mock: Value =
        serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap()).unwrap();
    assert!(
        mock["states"].get(old_identifier).is_some(),
        "this must exercise create-first: the old object is still alive at child-create entry: {mock:#}"
    );
    assert!(
        captured["resources"].as_array().unwrap().iter().any(|row| {
            row["current"]["identifier"] == old_identifier
                || row["deposed"].as_array().is_some_and(|instances| {
                    instances
                        .iter()
                        .any(|instance| instance["identifier"] == old_identifier)
                })
        }),
        "live old identifier {old_identifier} was lost by the acknowledged runtime-child intent write: {captured:#}"
    );
    // The plan has no concrete child Create or DeferredReplace, so preserving
    // the displaced current as deposed requires the runtime ReplacementWriteback.
    let deposed = at_entry["deposed"].as_array().unwrap_or_else(|| {
        panic!("runtime ReplacementWriteback did not depose the old current: {captured:#}")
    });
    assert_eq!(deposed.len(), 1, "{captured:#}");
    assert_eq!(deposed[0]["identifier"], old_identifier, "{captured:#}");
    assert_eq!(
        deposed[0]["attributes"], old["current"]["attributes"],
        "runtime ReplacementWriteback must retain the old attributes: {captured:#}"
    );

    // Reproduce a process stopping immediately after the acknowledged write,
    // even if another checkpoint was queued after the mock's entry snapshot.
    child.signal(libc::SIGKILL);
    assert!(!child.wait().success());
    fs::write(
        project.0.path().join("state/carina.state.json"),
        &captured_bytes,
    )
    .unwrap();
    let output = project
        .command()
        .args(["plan", ".", "--out", "recovery.plan.json"])
        .output()
        .unwrap();
    let message = text(&output);
    assert!(!output.status.success(), "{message}");
    assert!(message.contains("outcome is unknown"), "{message}");
    assert!(message.contains(identity), "{message}");
    assert!(message.contains("carina state forget"), "{message}");
    // Unknown-current recovery blocks a cleanup plan for the retained old
    // identifier; planning must leave the captured state intact.
    assert!(
        !project.0.path().join("recovery.plan.json").exists(),
        "{message}"
    );
    assert_eq!(project.state(), captured);
}

#[test]
fn create_intent_survives_sigkill_and_blocks_next_plan() {
    let project = Project::new();
    let mut child = project.delayed(".", false);
    child.signal(libc::SIGKILL);
    assert!(!child.wait().success());
    project.intent();
    let output = project.command().args(["plan", "."]).output().unwrap();
    let message = text(&output);
    assert!(!output.status.success(), "{message}");
    assert!(message.contains("outcome is unknown"), "{message}");
    assert!(message.contains("carina state forget"), "{message}");
}

#[test]
fn create_intent_unlocked_is_durable_before_dispatch() {
    let project = Project::new();
    let mut child = project.delayed(".", true);
    project.intent();
    project.release();
    assert!(child.wait().success());
}

#[test]
fn create_intent_saved_plan_is_durable_before_dispatch() {
    let project = Project::new();
    let output = project
        .command()
        .args(["plan", ".", "--out", "plan.json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let mut child = project.delayed("plan.json", false);
    project.intent();
    project.release();
    assert!(child.wait().success());
}

#[test]
fn create_intent_write_failure_never_calls_provider() {
    let project = Project::new();
    let directory = project.0.path().join("state");
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    let output = project
        .command()
        .args(["apply", ".", "--auto-approve", "--lock=false"])
        .env("CARINA_MOCK_CREATE_DELAY_MS", "1")
        .env("CARINA_MOCK_CREATE_DELAY_MS_FOR", "test.resource.tracked")
        .env(
            "CARINA_MOCK_CREATE_READY_PATH",
            project.0.path().join("ready"),
        )
        .output()
        .unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    let message = text(&output);
    assert!(!output.status.success(), "{message}");
    assert!(
        !project.0.path().join("ready").exists(),
        "provider create was called despite failed intent write: {message}"
    );
    assert!(
        message.contains("tracked") && message.contains("was not sent"),
        "{message}"
    );
}

#[test]
fn create_intent_no_resource_clears_previously_written_intent() {
    let project = Project::new();
    let mut child = project.delayed(".", false);
    project.intent();
    // Fail the mock's state load after the handshake, before it creates anything.
    fs::write(project.0.path().join("mock.json"), "invalid-json").unwrap();
    project.release();
    assert!(!child.wait().success());
    assert!(project.state()["resources"].as_array().unwrap().is_empty());
}

#[test]
fn create_intent_cancelled_not_created_clears_previously_written_intent() {
    let project = Project::new();
    let mut child = project.delayed(".", false);
    project.intent();
    child.signal(libc::SIGINT);
    wait_until(|| {
        fs::read_to_string(project.0.path().join("stderr"))
            .unwrap()
            .contains("Received shutdown signal: Interrupt.")
    });
    child.signal(libc::SIGTERM);
    assert_eq!(child.wait().code(), Some(130));
    assert!(project.state()["resources"].as_array().unwrap().is_empty());
}

#[test]
fn create_intent_create_before_destroy_already_deposes_previous_generation() {
    let project = Project::new();
    project.write("provider mock {}\nlet tracked = mock.test.resource { name_prefix = \"intent-\" replacement_key = \"one\" directives { create_before_destroy = true } }\n");
    let output = project
        .command()
        .args(["apply", ".", "--auto-approve"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let old_identifier = project.state()["resources"][0]["current"]["identifier"].clone();
    project.write("provider mock {}\nlet tracked = mock.test.resource { name_prefix = \"intent-\" replacement_key = \"two\" directives { create_before_destroy = true } }\n");
    let mut child = project.delayed(".", false);
    let intent = project.intent_at_entry();
    assert_eq!(
        intent["deposed"][0]["identifier"], old_identifier,
        "{intent:#}"
    );
    project.release();
    assert!(child.wait().success());
}

#[test]
fn create_intent_delete_first_replacement_is_durable_before_dispatch() {
    let project = Project::new();
    project.write("provider mock {}\nlet tracked = mock.test.resource { name_prefix = \"intent-\" replacement_key = \"one\" }\n");
    let output = project
        .command()
        .args(["apply", ".", "--auto-approve"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    project.write("provider mock {}\nlet tracked = mock.test.resource { name_prefix = \"intent-\" replacement_key = \"two\" }\n");
    let mut child = project.delayed(".", false);
    let intent = project.intent_at_entry();
    assert!(
        intent
            .get("deposed")
            .is_none_or(|value| value.as_array().unwrap().is_empty())
    );
    project.release();
    assert!(child.wait().success());
}

#[test]
fn create_intent_survives_failed_completion_write() {
    let project = Project::new();
    let mut child = project.delayed(".", false);
    project.intent();
    let directory = project.0.path().join("state");
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
    project.release();
    let status = child.wait();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!status.success());
    project.intent();
    let output = project.command().args(["plan", "."]).output().unwrap();
    assert!(!output.status.success());
    assert!(
        text(&output).contains("outcome is unknown"),
        "{}",
        text(&output)
    );
}
