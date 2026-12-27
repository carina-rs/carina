#![cfg(feature = "test-utils")]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use carina_core::hint::ProjectCommand;
use serde_json::Value;
use tempfile::TempDir;

const TARGET: &str = "mock.test.resource.target";

fn refresh_advice(project: &Project, saved: bool) -> String {
    let project_dir = if saved {
        project.0.path()
    } else {
        Path::new(".")
    };
    format!(
        "the state still holds this row as it was before this apply; run `{}` to read it again",
        ProjectCommand::new("state refresh", project_dir),
    )
}

struct Project(TempDir);

impl Project {
    fn new(source: &str) -> Self {
        let project = Self(tempfile::tempdir().unwrap());
        fs::write(project.0.path().join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(
            project.0.path().join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .unwrap();
        project.source(source);
        project.success(&project.command(&["init", "."]).output().unwrap());
        project
    }

    fn source(&self, source: &str) {
        fs::write(self.0.path().join("main.crn"), source).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(key);
            }
        }
        command
            .args(args)
            .current_dir(self.0.path())
            .env("NO_COLOR", "1")
            .env_remove("CARINA_TEST_FAIL_STATE_ROW")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", self.0.path().join("mock.json"))
            .env("CARINA_MOCK_OP_LOG", self.0.path().join("ops.log"));
        command
    }

    fn apply(&self, saved: bool, fail: Option<&str>) -> Output {
        self.apply_with_modes(saved, fail, &[])
    }

    fn apply_with_modes(&self, saved: bool, fail: Option<&str>, modes: &[(&str, &str)]) -> Output {
        if saved {
            self.success(
                &self
                    .command(&["plan", ".", "--out", "p.plan"])
                    .output()
                    .unwrap(),
            );
        }
        let mut command = self.command(&[
            "apply",
            "--auto-approve",
            if saved { "p.plan" } else { "." },
        ]);
        if let Some(address) = fail {
            command.env("CARINA_TEST_FAIL_STATE_ROW", address);
        }
        command.envs(modes.iter().copied()).output().unwrap()
    }

    fn success(&self, output: &Output) {
        assert!(output.status.success(), "{}", text(output));
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.0.path().join("carina.state.json")).unwrap()).unwrap()
    }

    fn no_changes(&self) {
        let output = self.command(&["plan", "."]).output().unwrap();
        self.success(&output);
        assert!(text(&output).contains("No changes"), "{}", text(&output));
    }

    fn import(&self, identifier: &str) {
        self.import_to("target", identifier);
    }

    fn import_to(&self, identity: &str, identifier: &str) {
        fs::write(
            self.0.path().join("import.crn"),
            format!(r#"import {{ to = mock.test.resource "{identity}" id = "{identifier}" }}"#),
        )
        .unwrap();
    }

    fn clear_log(&self) {
        fs::write(self.0.path().join("ops.log"), "").unwrap();
    }

    fn operations(&self, operation: &str) -> usize {
        fs::read_to_string(self.0.path().join("ops.log"))
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(&format!("{operation} ")))
            .count()
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn row<'a>(state: &'a Value, identity: &str) -> &'a Value {
    state["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["identity"] == identity)
        .unwrap()
}

fn source(comment: &str, key: &str, identity: &str) -> String {
    format!(
        r#"
let {identity} = mock.test.resource {{
  name_prefix = "target-"
  comment = "{comment}"
  replacement_key = "{key}"
  directives {{ create_before_destroy = true }}
}}
let sibling = mock.test.resource {{ name = "sibling" comment = "{comment}" }}
"#
    )
}

fn failure(output: &Output, address: &str) -> String {
    let message = text(output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(message.contains(address), "{message}");
    assert!(message.contains("provider operation finished"), "{message}");
    message
}

fn created_identifier(message: &str) -> &str {
    message
        .split_once("created identifier: ")
        .expect("error must report the created identifier")
        .1
        .split_once(';')
        .unwrap()
        .0
}

fn row_failure_message<'a>(message: &'a str, address: &str) -> &'a str {
    let marker = format!("row {address} could not be recorded");
    assert_eq!(message.matches(&marker).count(), 1, "{message}");
    message.lines().find(|line| line.contains(&marker)).unwrap()
}

fn blocked(output: &Output) {
    let message = text(output);
    assert_eq!(output.status.code(), Some(1), "{message}");
    assert!(message.contains(TARGET), "{message}");
    assert!(message.contains("its outcome is unknown"), "{message}");
}

fn recover_by_import(project: &Project, message: &str) {
    let identifier = created_identifier(message);
    project.import(identifier);
    project.success(&project.apply(false, None));
    let state = project.state();
    assert_eq!(row(&state, "target")["current"]["kind"], "applied");
    assert_eq!(row(&state, "target")["current"]["identifier"], identifier);
    fs::remove_file(project.0.path().join("import.crn")).unwrap();
    project.no_changes();
}

#[cfg(unix)]
mod cancellation {
    use super::*;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn wait_for(child: &mut Child, description: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "apply exited before {description}"
            );
            // wall-clock-ok: hang guard for a real CLI process and its provider/signal handshake.
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {description}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn interrupted_apply(
        project: &Project,
        command: &mut Command,
        ready: impl FnMut() -> bool,
        release: Option<&Path>,
    ) -> Output {
        let stdout = project.0.path().join("apply.stdout");
        let stderr = project.0.path().join("apply.stderr");
        let mut child = KillOnDrop(
            command
                .stdin(Stdio::null())
                .stdout(fs::File::create(&stdout).unwrap())
                .stderr(fs::File::create(&stderr).unwrap())
                .spawn()
                .unwrap(),
        );
        wait_for(&mut child.0, "provider entry", ready);
        // SAFETY: the PID belongs to the live child owned by KillOnDrop, and
        // SIGINT is a platform signal constant, as in apply_real_signal_cleanup_e2e.
        assert_eq!(
            unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) },
            0,
            "send SIGINT to apply"
        );
        wait_for(&mut child.0, "SIGINT acknowledgement", || {
            fs::read_to_string(&stderr)
                .unwrap()
                .contains("Received shutdown signal: Interrupt.")
        });
        if let Some(release) = release {
            // Keep the provider call pending until the CLI has observed SIGINT.
            fs::write(release, b"release\n").unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            // wall-clock-ok: hang guard for a real CLI process completing cancellation cleanup.
            assert!(
                Instant::now() < deadline,
                "apply did not finish cancellation\nstdout:\n{}\nstderr:\n{}",
                fs::read_to_string(&stdout).unwrap(),
                fs::read_to_string(&stderr).unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        Output {
            status,
            stdout: fs::read(stdout).unwrap(),
            stderr: fs::read(stderr).unwrap(),
        }
    }

    fn interrupted_create(fail: bool) -> (Project, Output) {
        let project = Project::new(
            r#"
let a = mock.test.resource { name = "a" }
let c = mock.test.resource { name = "c" parent = a.identifier }
"#,
        );
        let ready = project.0.path().join("create.ready");
        let release = project.0.path().join("create.release");
        let mut command = project.command(&["apply", ".", "--auto-approve"]);
        command
            .env("CARINA_MOCK_CREATE_DELAY_MS_FOR", "test.resource.a")
            .env("CARINA_MOCK_CREATE_DELAY_MS", "1")
            .env("CARINA_MOCK_CREATE_READY_PATH", &ready)
            .env("CARINA_MOCK_CREATE_RELEASE_PATH", &release);
        if fail {
            command.env("CARINA_TEST_FAIL_STATE_ROW", "mock.test.resource.a");
        }
        let output = interrupted_apply(&project, &mut command, || ready.exists(), Some(&release));
        assert_eq!(project.operations("create"), 1, "{}", text(&output));
        (project, output)
    }

    #[test]
    fn sigint_live_create_row_failure_reports_identifier_and_import_advice_once() {
        let (project, output) = interrupted_create(true);
        let message = text(&output);
        assert_eq!(output.status.code(), Some(130), "{message}");
        for detail in [
            "Cancellation cleanup: state flushed, but",
            "row mock.test.resource.a could not be recorded",
            "use this identifier for import",
            "injected state encoding failure for mock.test.resource.a",
        ] {
            assert_eq!(message.matches(detail).count(), 1, "{message}");
        }
        assert!(!message.contains("state flush failed"), "{message}");
        assert_eq!(
            row(&project.state(), "a")["current"]["kind"],
            "create_outcome_unknown"
        );
        let cloud: Value =
            serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap()).unwrap();
        let (identifier, _) = cloud["states"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, attributes)| attributes["name"] == "a")
            .expect("the interrupted create must finish in the mock cloud");
        assert_eq!(created_identifier(&message), identifier);
    }

    #[test]
    fn sigint_saved_plan_update_row_failure_reports_refresh_advice_and_keeps_prior_row() {
        let project =
            Project::new(r#"let a = mock.test.resource { name = "a" comment = "before" }"#);
        project.success(&project.apply(false, None));
        let prior = row(&project.state(), "a").clone();
        project.source(r#"let a = mock.test.resource { name = "a" comment = "after" }"#);
        project.success(
            &project
                .command(&["plan", ".", "--out", "p.plan"])
                .output()
                .unwrap(),
        );

        let trace = project.0.path().join("update.trace");
        let mut command = project.command(&["apply", "p.plan", "--auto-approve"]);
        command
            .env("CARINA_TEST_FAIL_STATE_ROW", "mock.test.resource.a")
            .env("CARINA_MOCK_UPDATE_DELAY_MS", "2500")
            .env("CARINA_MOCK_UPDATE_TRACE_PATH", &trace);
        // The trace records entry before UPDATE_DELAY_MS; the operation log
        // records completion, which is too late to interrupt a single update.
        let output = interrupted_apply(
            &project,
            &mut command,
            || {
                fs::read_to_string(&trace).is_ok_and(|trace| {
                    trace
                        .lines()
                        .any(|line| line.starts_with("start test.resource.a "))
                })
            },
            None,
        );
        let message = text(&output);
        assert_eq!(output.status.code(), Some(130), "{message}");
        assert_eq!(
            message
                .matches("Cancellation cleanup: state flushed, but")
                .count(),
            1,
            "{message}"
        );
        assert_eq!(
            message
                .matches("row mock.test.resource.a could not be recorded")
                .count(),
            1,
            "{message}"
        );
        assert!(
            message.contains(&refresh_advice(&project, true)),
            "{message}"
        );
        assert!(!message.contains("state flush failed"), "{message}");
        assert_eq!(row(&project.state(), "a"), &prior);
        let cloud: Value =
            serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap()).unwrap();
        let identifier = prior["current"]["identifier"].as_str().unwrap();
        assert_eq!(cloud["states"][identifier]["comment"], "after");
    }

    #[test]
    fn sigint_live_create_without_row_failure_reports_exact_successful_flush() {
        let (project, output) = interrupted_create(false);
        let message = text(&output);
        assert_eq!(output.status.code(), Some(130), "{message}");
        let terminal: Vec<_> = message
            .lines()
            .filter(|line| line.starts_with("Cancellation cleanup: state flushed"))
            .collect();
        assert_eq!(
            terminal,
            ["Cancellation cleanup: state flushed."],
            "{message}"
        );
        assert!(!message.contains("state flush failed"), "{message}");
        assert_eq!(row(&project.state(), "a")["current"]["kind"], "applied");
    }
}

#[test]
fn failed_update_encoding_keeps_prior_row_and_saves_sibling() {
    for saved in [false, true] {
        let project = Project::new(&source("before", "one", "target"));
        project.success(&project.apply(false, None));
        let prior = row(&project.state(), "target").clone();
        project.source(&source("after", "one", "target"));
        let message = failure(&project.apply(saved, Some(TARGET)), "test.resource.target");
        assert!(
            message.contains(&refresh_advice(&project, saved)),
            "{message}"
        );
        let state = project.state();
        assert_eq!(row(&state, "target"), &prior);
        assert_eq!(
            row(&state, "sibling")["current"]["attributes"]["comment"],
            "after"
        );
        project.no_changes();
        assert_eq!(
            row(&project.state(), "target")["current"]["attributes"]["comment"],
            "before"
        );
        let refresh = if saved {
            let printed_path = message
                .split_once("run `carina state refresh ")
                .expect("saved-plan refresh hint must include the project path")
                .1
                .split_once("` to read it again")
                .unwrap()
                .0;
            let refresh_path = printed_path
                .strip_prefix('\'')
                .and_then(|path| path.strip_suffix('\''))
                .map(|path| path.replace("'\\''", "'"))
                .unwrap_or_else(|| printed_path.to_owned());
            let elsewhere = tempfile::tempdir().unwrap();
            project
                .command(&["state", "refresh", &refresh_path])
                .current_dir(elsewhere.path())
                .output()
                .unwrap()
        } else {
            project
                .command(&["state", "refresh", "."])
                .output()
                .unwrap()
        };
        assert_eq!(refresh.status.code(), Some(0), "{}", text(&refresh));
        assert_eq!(
            row(&project.state(), "target")["current"]["attributes"]["comment"],
            "after"
        );
        project.no_changes();
    }
}

#[test]
fn failed_runtime_child_delete_preserves_the_whole_prior_row() {
    for saved in [false, true] {
        let project = Project::new(
            r#"
let x = mock.test.resource { name = "x" }
let producer = mock.test.deferred_source { name = "p" }
let rs = for (_, v) in producer.generated_strings {
  mock.test.resource { name = v parent = x.identifier }
}
"#,
        );
        project.success(&project.apply_with_modes(
            false,
            None,
            &[("CARINA_MOCK_GENERATED_STRINGS", r#"["a","b"]"#)],
        ));
        let before = project.state();
        let prior = row(&before, "rs[0]").clone();
        assert_eq!(
            prior["current"]["attributes"]["parent"],
            row(&before, "x")["current"]["attributes"]["identifier"]
        );
        assert!(
            prior["dependency_bindings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|dependency| dependency["identity"] == "x")
        );
        project.source(
            r#"
let x = mock.test.resource { name = "x" }
let producer = mock.test.deferred_source { name = "p2" }
let rs = for (_, v) in producer.generated_strings {
  mock.test.resource { name = v }
}
"#,
        );
        let output = project.apply_with_modes(
            saved,
            None,
            &[
                ("CARINA_MOCK_GENERATED_STRINGS", r#"["a","b"]"#),
                ("CARINA_MOCK_DELETE_FAIL_FOR", "mock.test.resource.rs[0]"),
            ],
        );
        let message = text(&output);
        assert_eq!(output.status.code(), Some(1), "{message}");
        assert!(
            message.contains(
                "CARINA_MOCK_DELETE_FAIL_FOR requested delete failure for test.resource.rs[0]"
            ),
            "{message}"
        );
        assert!(
            !message.contains("provider operation finished but row"),
            "{message}"
        );
        let state = project.state();
        let retained = row(&state, "rs[0]");
        assert_eq!(retained, &prior, "{message}");
        assert!(
            retained["dependency_bindings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|dependency| dependency["identity"] == "x"),
            "dependency on x must survive the failed delete: {message}"
        );
    }
}

#[test]
fn failed_update_encoding_keeps_the_returned_identifier_and_refreshes_without_another_create() {
    for saved in [false, true] {
        let project = Project::new(
            r#"let target = mock.test.resource { name = "target" comment = "before" }"#,
        );
        project.success(&project.apply(false, None));
        let mut prior = row(&project.state(), "target").clone();
        project.source(r#"let target = mock.test.resource { name = "target" comment = "after" }"#);
        project.clear_log();
        let message = failure(
            &project.apply_with_modes(
                saved,
                Some(TARGET),
                &[("CARINA_MOCK_UPDATE_RESULT_IDENTIFIER", "new-id")],
            ),
            TARGET,
        );
        assert!(
            message.contains(&refresh_advice(&project, saved)),
            "{message}"
        );
        prior["current"]["identifier"] = serde_json::json!("new-id");
        assert_eq!(row(&project.state(), "target"), &prior);
        project.no_changes();
        project.success(
            &project
                .command(&["state", "refresh", "."])
                .output()
                .unwrap(),
        );
        assert_eq!(
            row(&project.state(), "target")["current"]["attributes"]["comment"],
            "after"
        );
        project.no_changes();
        assert_eq!(project.operations("create"), 0);
        let cloud: Value =
            serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap()).unwrap();
        assert_eq!(cloud["states"].as_object().unwrap().len(), 1);
        assert_eq!(cloud["states"]["new-id"]["comment"], "after");
    }
}

#[test]
fn failed_create_encoding_keeps_own_record_and_reports_identifier() {
    for saved in [false, true] {
        let project = Project::new(&source("after", "one", "target"));
        let message = failure(&project.apply(saved, Some(TARGET)), "test.resource.target");
        let state = project.state();
        let target = row(&state, "target");
        assert_eq!(target["current"]["kind"], "create_outcome_unknown");
        assert_eq!(target["prefixes"]["name"], "target-");
        let issued = target["current"]["issued_names"]["name"].as_str().unwrap();
        assert!(issued.starts_with("target-"));
        let cloud: Value =
            serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap()).unwrap();
        let (identifier, _) = cloud["states"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, attributes)| attributes["name"] == issued)
            .expect("the recorded issued name must belong to this create");
        assert!(message.contains(identifier), "{message}");
        assert_eq!(created_identifier(&message), identifier);
        assert!(message.contains("import"), "{message}");
        assert!(
            message.contains("the state records this create as outcome unknown"),
            "{message}"
        );
        assert!(!message.contains("carina state refresh"), "{message}");
        assert_eq!(row(&state, "sibling")["current"]["kind"], "applied");
        blocked(&project.command(&["plan", "."]).output().unwrap());
        project.clear_log();
        blocked(&project.apply(false, None));
        assert_eq!(project.operations("create"), 0);
        recover_by_import(&project, &message);
    }
}

#[test]
fn failed_replacement_encoding_keeps_only_live_old_generations() {
    for saved in [false, true] {
        for old_deleted in [false, true] {
            let project = Project::new(&source("before", "one", "target"));
            project.success(&project.apply(false, None));
            let old = row(&project.state(), "target")["current"]["identifier"]
                .as_str()
                .unwrap()
                .to_owned();
            project.source(&source("after", "two", "target"));
            let modes = if old_deleted {
                vec![]
            } else {
                vec![
                    ("CARINA_MOCK_DELETE_FAIL_FOR", TARGET),
                    ("CARINA_MOCK_DELETE_FAIL_IDENTIFIER", old.as_str()),
                ]
            };
            let message = failure(
                &project.apply_with_modes(saved, Some(TARGET), &modes),
                "test.resource.target",
            );
            let state = project.state();
            let target = row(&state, "target");
            assert_eq!(target["current"]["kind"], "create_outcome_unknown");
            let deposed = target["deposed"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            assert_eq!(
                deposed
                    .iter()
                    .any(|generation| generation["identifier"] == old),
                !old_deleted
            );
            if old_deleted {
                assert!(!state.to_string().contains(&old), "{state:#}");
            }
            let cloud: Value =
                serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap())
                    .unwrap();
            assert_eq!(
                cloud["states"].as_object().unwrap().contains_key(&old),
                !old_deleted
            );
            assert_eq!(
                row(&state, "sibling")["current"]["attributes"]["comment"],
                "after"
            );
            project.clear_log();
            blocked(&project.apply(false, None));
            recover_by_import(&project, &message);
            assert!(!project.state().to_string().contains(&old));
            project.success(&project.apply(false, None));
            project.no_changes();
            assert_eq!(project.operations("delete"), usize::from(!old_deleted));
        }
    }
}

#[test]
fn failed_moved_destination_keeps_source_and_saves_sibling() {
    for saved in [false, true] {
        let seed = source("before", "one", "target")
            .replace("name_prefix = \"target-\"", "name = \"target\"");
        let project = Project::new(&seed);
        project.success(&project.apply(false, None));
        let prior = row(&project.state(), "target").clone();
        project.source(&format!("moved {{ from = mock.test.resource 'target' to = mock.test.resource 'destination' }}\n{}", source("after", "one", "destination").replace("name_prefix = \"target-\"", "name = \"target\"")));
        let message = failure(
            &project.apply(saved, Some("mock.test.resource.destination")),
            "test.resource.destination",
        );
        assert!(!message.contains("carina state refresh"), "{message}");
        assert!(
            message.contains("the state keeps the move source"),
            "{message}"
        );
        let state = project.state();
        assert_eq!(row(&state, "target"), &prior);
        assert!(
            !state["resources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["identity"] == "destination")
        );
        assert_eq!(
            row(&state, "sibling")["current"]["attributes"]["comment"],
            "after"
        );
    }
}

#[test]
fn failed_moved_replacement_can_import_or_forget_at_its_destination() {
    const DESTINATION: &str = "mock.test.resource.b";
    for old_deleted in [false, true] {
        for import in [false, true] {
            let project = Project::new(&source("before", "one", "a"));
            project.success(&project.apply(false, None));
            let old = row(&project.state(), "a")["current"]["identifier"]
                .as_str()
                .unwrap()
                .to_owned();
            project.source(&format!(
                "moved {{ from = mock.test.resource 'a' to = mock.test.resource 'b' }}\n{}",
                source("after", "two", "b"),
            ));
            let modes = if old_deleted {
                vec![]
            } else {
                vec![
                    ("CARINA_MOCK_DELETE_FAIL_FOR", "*"),
                    ("CARINA_MOCK_DELETE_FAIL_IDENTIFIER", old.as_str()),
                ]
            };
            let message = failure(
                &project.apply_with_modes(false, Some(DESTINATION), &modes),
                DESTINATION,
            );
            assert!(
                message.contains("outcome unknown at mock.test.resource.b"),
                "{message}"
            );
            let state = project.state();
            assert!(
                !state["resources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["identity"] == "a")
            );
            let destination = row(&state, "b");
            assert_eq!(destination["current"]["kind"], "create_outcome_unknown");
            let deposed = destination["deposed"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            assert_eq!(
                deposed
                    .iter()
                    .any(|generation| generation["identifier"] == old),
                !old_deleted
            );
            if import {
                let identifier = created_identifier(&message);
                // The state already records the move, and each destination allows only one block.
                project.source(&source("after", "two", "b"));
                project.import_to("b", identifier);
                project.success(&project.apply(false, None));
                let state = project.state();
                assert_eq!(row(&state, "b")["current"]["kind"], "applied");
                assert_eq!(row(&state, "b")["current"]["identifier"], identifier);
                assert!(!state.to_string().contains(&old), "{state:#}");
                fs::remove_file(project.0.path().join("import.crn")).unwrap();
                project.no_changes();
            } else {
                project.success(
                    &project
                        .command(&[
                            "state",
                            "forget",
                            "mock.test.resource",
                            "b",
                            "--auto-approve",
                        ])
                        .output()
                        .unwrap(),
                );
            }
        }
    }
}

#[test]
fn provider_and_row_failures_both_appear_once_on_live_and_saved_plan_apply() {
    for saved in [false, true] {
        let project = Project::new(
            r#"
let target = mock.test.resource { name = "target" }
let failed = mock.test.resource { name = "failed" }
"#,
        );
        let message = failure(
            &project.apply_with_modes(
                saved,
                Some(TARGET),
                &[("CARINA_MOCK_CREATE_FAIL_FOR", "test.resource.failed")],
            ),
            TARGET,
        );
        for cause in [
            "CARINA_MOCK_CREATE_FAIL_FOR requested create failure for test.resource.failed",
            "injected state encoding failure for mock.test.resource.target",
            "Apply failed. 1 succeeded, 1 failed.",
            "create mock.test.resource.failed: provider error",
        ] {
            assert_eq!(message.matches(cause).count(), 1, "{message}");
        }
        assert_eq!(
            row(&project.state(), "target")["current"]["kind"],
            "create_outcome_unknown"
        );
    }
}

#[test]
fn failed_release_keeps_updated_row_and_next_apply_converges() {
    const ADDRESS: &str = "mock.test.keyed_partial_update_list.target";
    let source = |value: &str, extra: &str| {
        format!(
            r#"let target = mock.test.keyed_partial_update_list {{
  name = "target"
  target_group_attribute {{ key = "a" value = "{value}" }}
  {extra}
}}
"#
        )
    };
    for saved in [false, true] {
        let project = Project::new(&source(
            "1",
            r#"target_group_attribute { key = "b" value = "2" }"#,
        ));
        project.success(&project.apply(false, None));
        project.source(&source("10", ""));
        let message = failure(
            &project.apply_with_modes(
                saved,
                None,
                &[
                    ("CARINA_MOCK_PARTIAL_UPDATE_FOR", ADDRESS),
                    (
                        "CARINA_MOCK_PARTIAL_UPDATE_MISSING",
                        "target_group_attributes",
                    ),
                ],
            ),
            ADDRESS,
        );
        assert!(
            message.contains("cannot release keyed list entries"),
            "{message}"
        );
        assert!(
            message.contains(
                "the state holds the updated values; only the key release was not recorded"
            ),
            "{message}"
        );
        assert!(!message.contains("carina state refresh"), "{message}");
        let state = project.state();
        assert_eq!(row(&state, "target")["current"]["kind"], "applied");
        assert_eq!(
            row(&state, "target")["current"]["partial_read"]["missing_attributes"],
            serde_json::json!(["target_group_attributes"])
        );
        project.success(&project.apply(false, None));
        project.no_changes();
    }
}

#[test]
fn two_failed_updates_keep_both_prior_rows_and_save_the_rest() {
    let source = |comment: &str, extra: &str| {
        format!(
            r#"
let a = mock.test.resource {{ name = "a" comment = "{comment}" }}
let b = mock.test.resource {{ name = "b" comment = "{comment}" }}
let c = mock.test.resource {{ name = "c" comment = "{comment}" }}
{extra}
"#
        )
    };
    for saved in [false, true] {
        let project = Project::new(&source(
            "before",
            r#"let gone = mock.test.resource { name = "gone" }"#,
        ));
        project.success(&project.apply(false, None));
        let prior = project.state();
        project.source(&source("after", ""));
        let message = failure(
            &project.apply(saved, Some("mock.test.resource.a,mock.test.resource.b")),
            "mock.test.resource.a",
        );
        for address in ["mock.test.resource.a", "mock.test.resource.b"] {
            assert!(
                row_failure_message(&message, address).contains(&refresh_advice(&project, saved)),
                "{message}"
            );
        }
        let state = project.state();
        for identity in ["a", "b"] {
            assert_eq!(row(&state, identity), row(&prior, identity), "{message}");
        }
        assert_eq!(
            row(&state, "c")["current"]["attributes"]["comment"],
            "after"
        );
        let rows = state["resources"].as_array().unwrap();
        assert!(rows.iter().all(|row| row["identity"] != "gone"));
        assert_eq!(rows.len(), 3);
        project.no_changes();
        let refresh = project
            .command(&["state", "refresh", "."])
            .output()
            .unwrap();
        assert_eq!(refresh.status.code(), Some(0), "{}", text(&refresh));
        let state = project.state();
        for identity in ["a", "b"] {
            assert_eq!(
                row(&state, identity)["current"]["attributes"]["comment"],
                "after"
            );
        }
        project.no_changes();
    }
}

#[test]
fn failed_update_and_failed_create_each_get_their_own_fallback() {
    const A: &str = "mock.test.resource.a";
    const N: &str = "mock.test.resource.n";
    for saved in [false, true] {
        let project = Project::new(
            r#"
let a = mock.test.resource { name = "a" comment = "before" }
let c = mock.test.resource { name = "c" comment = "before" }
"#,
        );
        project.success(&project.apply(false, None));
        let prior = row(&project.state(), "a").clone();
        project.source(
            r#"
let a = mock.test.resource { name = "a" comment = "after" }
let n = mock.test.resource { name = "n" }
let c = mock.test.resource { name = "c" comment = "after" }
"#,
        );
        let message = failure(
            &project.apply(saved, Some("mock.test.resource.a,mock.test.resource.n")),
            A,
        );
        assert!(
            row_failure_message(&message, A).contains(&refresh_advice(&project, saved)),
            "{message}"
        );
        let identifier = created_identifier(row_failure_message(&message, N));
        let state = project.state();
        assert_eq!(row(&state, "a"), &prior, "{message}");
        assert_eq!(
            row(&state, "n")["current"]["kind"],
            "create_outcome_unknown"
        );
        assert_eq!(
            row(&state, "c")["current"]["attributes"]["comment"],
            "after"
        );
        assert_eq!(state["resources"].as_array().unwrap().len(), 3);
        let cloud: Value =
            serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap()).unwrap();
        let (expected_identifier, _) = cloud["states"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, attributes)| attributes["name"] == "n")
            .expect("the reported identifier must belong to n");
        assert_eq!(identifier, expected_identifier);
        let output = project.command(&["plan", "."]).output().unwrap();
        let blocked = text(&output);
        assert_eq!(output.status.code(), Some(1), "{blocked}");
        assert!(blocked.contains(N), "{blocked}");
        assert!(blocked.contains("its outcome is unknown"), "{blocked}");
        project.import_to("n", identifier);
        project.success(&project.apply(false, None));
        fs::remove_file(project.0.path().join("import.crn")).unwrap();
        let refresh = project
            .command(&["state", "refresh", "."])
            .output()
            .unwrap();
        assert_eq!(refresh.status.code(), Some(0), "{}", text(&refresh));
        let state = project.state();
        assert_eq!(
            row(&state, "a")["current"]["attributes"]["comment"],
            "after"
        );
        assert_eq!(row(&state, "n")["current"]["kind"], "applied");
        assert_eq!(row(&state, "n")["current"]["identifier"], identifier);
        project.no_changes();
    }
}

#[test]
fn failed_create_and_failed_replacement_keep_the_live_old_generation() {
    const N: &str = "mock.test.resource.n";
    let source = |comment: &str, key: &str, extra: &str| {
        format!(
            r#"
let target = mock.test.resource {{
  name_prefix = "target-"
  comment = "{comment}"
  replacement_key = "{key}"
  directives {{ create_before_destroy = true }}
}}
let c = mock.test.resource {{ name = "c" comment = "{comment}" }}
{extra}
"#
        )
    };
    for saved in [false, true] {
        for old_deleted in [false, true] {
            let project = Project::new(&source("before", "one", ""));
            project.success(&project.apply(false, None));
            let old = row(&project.state(), "target")["current"]["identifier"]
                .as_str()
                .unwrap()
                .to_owned();
            project.source(&source(
                "after",
                "two",
                r#"let n = mock.test.resource { name = "n" }"#,
            ));
            let modes = if old_deleted {
                vec![]
            } else {
                vec![
                    ("CARINA_MOCK_DELETE_FAIL_FOR", TARGET),
                    ("CARINA_MOCK_DELETE_FAIL_IDENTIFIER", old.as_str()),
                ]
            };
            let message = failure(
                &project.apply_with_modes(
                    saved,
                    Some("mock.test.resource.n,mock.test.resource.target"),
                    &modes,
                ),
                TARGET,
            );
            let n_identifier = created_identifier(row_failure_message(&message, N));
            let target_identifier = created_identifier(row_failure_message(&message, TARGET));
            assert_ne!(n_identifier, target_identifier);
            assert_ne!(target_identifier, old);
            let state = project.state();
            let n = row(&state, "n");
            let target = row(&state, "target");
            for row in [n, target] {
                assert_eq!(row["current"]["kind"], "create_outcome_unknown");
            }
            assert!(n["deposed"].as_array().is_none_or(Vec::is_empty));
            let deposed = target["deposed"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            assert_eq!(deposed.len(), usize::from(!old_deleted));
            if old_deleted {
                assert!(!state.to_string().contains(&old), "{state:#}");
            } else {
                assert_eq!(deposed[0]["identifier"], old);
            }
            let cloud: Value =
                serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap())
                    .unwrap();
            assert_eq!(cloud["states"][n_identifier]["name"], "n");
            let issued = target["current"]["issued_names"]["name"].as_str().unwrap();
            assert!(issued.starts_with("target-"));
            assert_eq!(cloud["states"][target_identifier]["name"], issued);
            assert_eq!(cloud["states"][target_identifier]["replacement_key"], "two");
            assert_eq!(
                cloud["states"].as_object().unwrap().contains_key(&old),
                !old_deleted
            );
            assert_eq!(
                row(&state, "c")["current"]["attributes"]["comment"],
                "after"
            );
            assert_eq!(state["resources"].as_array().unwrap().len(), 3);
            project.clear_log();
            let output = project.command(&["plan", "."]).output().unwrap();
            let blocked = text(&output);
            assert_eq!(output.status.code(), Some(1), "{blocked}");
            assert!(blocked.contains("its outcome is unknown"), "{blocked}");
            fs::write(
                project.0.path().join("import.crn"),
                format!(
                    r#"
import {{ to = mock.test.resource "n" id = "{n_identifier}" }}
import {{ to = mock.test.resource "target" id = "{target_identifier}" }}
"#
                ),
            )
            .unwrap();
            project.success(&project.apply(false, None));
            fs::remove_file(project.0.path().join("import.crn")).unwrap();
            let state = project.state();
            for (identity, identifier) in [("n", n_identifier), ("target", target_identifier)] {
                assert_eq!(row(&state, identity)["current"]["kind"], "applied");
                assert_eq!(row(&state, identity)["current"]["identifier"], identifier);
            }
            assert!(!state.to_string().contains(&old), "{state:#}");
            assert_eq!(project.operations("delete"), usize::from(!old_deleted));
            project.no_changes();
        }
    }
}

#[test]
fn two_failed_releases_keep_both_updated_rows() {
    let source = |value: &str, extra: &str, plain: &str| {
        format!(
            r#"
let a = mock.test.keyed_partial_update_list {{
  name = "a"
  target_group_attribute {{ key = "a" value = "{value}" }}
  {extra}
}}
let b = mock.test.keyed_partial_update_list {{
  name = "b"
  target_group_attribute {{ key = "a" value = "{value}" }}
  {extra}
}}
{plain}
"#
        )
    };
    for saved in [false, true] {
        let project = Project::new(&source(
            "1",
            r#"target_group_attribute { key = "b" value = "2" }"#,
            "",
        ));
        project.success(&project.apply(false, None));
        let prior = project.state();
        // The wildcard makes every update partial, so create the plain sibling.
        project.source(&source(
            "10",
            "",
            r#"let c = mock.test.resource { name = "c" comment = "after" }"#,
        ));
        let message = failure(
            &project.apply_with_modes(
                saved,
                None,
                &[
                    ("CARINA_MOCK_PARTIAL_UPDATE_FOR", "*"),
                    (
                        "CARINA_MOCK_PARTIAL_UPDATE_MISSING",
                        "target_group_attributes",
                    ),
                ],
            ),
            "mock.test.keyed_partial_update_list.a",
        );
        for identity in ["a", "b"] {
            let address = format!("mock.test.keyed_partial_update_list.{identity}");
            let sentence = row_failure_message(&message, &address);
            assert!(
                sentence.contains(&format!(
                    "cannot release keyed list entries for {address}.target_group_attributes"
                )),
                "{message}"
            );
            assert!(
                sentence.contains(
                    "the state holds the updated values; only the key release was not recorded"
                ),
                "{message}"
            );
        }
        let state = project.state();
        for identity in ["a", "b"] {
            let current = &row(&state, identity)["current"];
            assert_eq!(current["kind"], "applied");
            assert_eq!(
                current["identifier"],
                row(&prior, identity)["current"]["identifier"]
            );
            assert_eq!(
                current["partial_read"]["missing_attributes"],
                serde_json::json!(["target_group_attributes"])
            );
        }
        assert_eq!(row(&state, "c")["current"]["kind"], "applied");
        assert_eq!(
            row(&state, "c")["current"]["attributes"]["comment"],
            "after"
        );
        assert!(row(&state, "c")["current"]["partial_read"].is_null());
        assert_eq!(state["resources"].as_array().unwrap().len(), 3);
        project.success(&project.apply(false, None));
        project.no_changes();
    }
}

// Compare complete rows, retaining stable names and all fallback metadata.
fn normalized_rows(project: &Project) -> Value {
    fn normalize(value: &mut Value, replacements: &[(String, String)]) {
        match value {
            Value::String(text) => {
                if let Some((_, replacement)) = replacements
                    .iter()
                    .find(|(from, _)| from.as_str() == text.as_str())
                {
                    *text = replacement.clone();
                }
            }
            Value::Array(values) => values.iter_mut().for_each(|v| normalize(v, replacements)),
            Value::Object(fields) => {
                fields.remove("started_at");
                for value in fields.values_mut() {
                    normalize(value, replacements);
                }
            }
            _ => {}
        }
    }
    let cloud: Value =
        serde_json::from_slice(&fs::read(project.0.path().join("mock.json")).unwrap()).unwrap();
    let mut replacements = Vec::new();
    for (identifier, attributes) in cloud["states"].as_object().unwrap() {
        let name = attributes["name"].as_str().unwrap();
        let identity = if name.starts_with("target-") {
            "target"
        } else {
            name
        };
        replacements.push((identifier.clone(), format!("<{identity}-id>")));
        if identity == "target" {
            replacements.push((format!("{name}-id"), "<target-id>".into()));
            replacements.push((name.to_owned(), "<target-name>".into()));
        }
    }
    let mut rows = project.state()["resources"].clone();
    normalize(&mut rows, &replacements);
    rows.as_array_mut()
        .unwrap()
        .sort_by_key(|row| row["identity"].as_str().unwrap().to_owned());
    rows
}

#[test]
fn live_and_saved_plan_failures_record_equal_rows_and_error_sentences() {
    for update in [false, true] {
        let outcomes: Vec<_> = [false, true]
            .into_iter()
            .map(|saved| {
                let project = Project::new(&source(
                    if update { "before" } else { "after" },
                    "one",
                    "target",
                ));
                if update {
                    project.success(&project.apply(false, None));
                    project.source(&source("after", "one", "target"));
                }
                let message = failure(&project.apply(saved, Some(TARGET)), TARGET);
                let mut sentence = message
                    .lines()
                    .find(|line| line.contains("provider operation finished but row"))
                    .unwrap()
                    .replace(&refresh_advice(&project, saved), "<refresh-advice>");
                if !update {
                    sentence = sentence.replace(created_identifier(&message), "<target-id>");
                }
                (normalized_rows(&project), sentence)
            })
            .collect();
        assert_eq!(outcomes[0], outcomes[1], "update={update}");
    }
}
