use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use carina_core::hint::ProjectCommand;
use serde_json::Value;
use tempfile::TempDir;

const APPLY: &[&str] = &["apply", "--auto-approve", "."];
const DESTROY: &[&str] = &["destroy", "--auto-approve", "."];
const A: &str = "test.resource.a";
const B: &str = "test.resource.b";
const A_OLD: &str = "let a = mock.test.resource { name = 'a' comment = 'old' }\n";
const A_NEW: &str = "let a = mock.test.resource { name = 'a' comment = 'new' }\n";
const DEPENDENT_B: &str = "let b = mock.test.resource { name = 'b' comment = a.comment }\n";

struct Scenario {
    project: TempDir,
    state: PathBuf,
    mock_state: PathBuf,
}

impl Scenario {
    fn new(source: &str) -> Self {
        let project = tempfile::tempdir().expect("create temporary project");
        fs::write(project.path().join("providers.crn"), "provider mock {}\n")
            .expect("write providers.crn");
        fs::write(
            project.path().join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .expect("write backend.crn");
        let scenario = Self {
            state: project.path().join("carina.state.json"),
            mock_state: project.path().join("mock-provider-state.json"),
            project,
        };
        scenario.write_main(source);
        scenario.success(&["init", "."]);
        scenario
    }

    fn seeded() -> Self {
        let scenario = Self::new(A_OLD);
        scenario.success(APPLY);
        assert_eq!(
            applied(&read_json(&scenario.state), A)["current"]["attributes"]["comment"],
            "old",
        );
        scenario
    }

    fn write_main(&self, source: &str) {
        fs::write(self.project.path().join("main.crn"), source).expect("write main.crn");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(self.project.path())
            .env("PWD", self.project.path())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("RUST_BACKTRACE", "0")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .stdin(Stdio::null())
            .args(args);
        command
    }

    fn success(&self, args: &[&str]) {
        let output = self.command(args).output().expect("run carina");
        assert_success(&output);
        self.assert_unlocked();
    }

    fn panic(&self, args: &[&str], operation: &str, address: &str) -> Output {
        let mut command = self.command(args);
        command.env("CARINA_MOCK_PANIC_FOR", format!("{operation}:{address}"));
        if operation == "create" {
            command
                .env("CARINA_MOCK_CREATE_ENTRY_STATE_PATH", &self.state)
                .env(
                    "CARINA_MOCK_CREATE_ENTRY_SNAPSHOT_PATH",
                    self.project.path().join("create-entry.json"),
                );
        }
        let output = command.output().expect("run panicking carina");
        assert_panic(&output, operation, address);
        output
    }

    fn assert_unlocked(&self) {
        let lock = self.state.with_extension("lock");
        assert!(!lock.exists(), "state lock remains at {}", lock.display());
    }

    fn assert_unsaved_and_force_unlock(&self, output: &Output, operation: &str, address: &str) {
        assert_unsaved(output, operation, address);
        let lock = read_json(&self.state.with_extension("lock"));
        let id = lock["id"].as_str().expect("retained lock has an id");
        assert!(!id.is_empty(), "retained lock id must not be empty");
        let recovery = ProjectCommand::new("force-unlock", Path::new("."))
            .with_argument(id)
            .to_string();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let printed = stderr
            .lines()
            .find_map(|line| {
                line.strip_prefix("Check them against the provider, then run: `")
                    .and_then(|command| command.strip_suffix('`'))
            })
            .expect("panic must advertise the retained lock's recovery command");
        assert_eq!(printed, recovery, "{}", output_text(output));
        // The default project path is omitted; execute the printed arguments
        // with the same project directory as the panicking command.
        let args: Vec<_> = printed
            .strip_prefix("carina ")
            .unwrap()
            .split_whitespace()
            .collect();
        let unlocked = self
            .command(&args)
            .output()
            .expect("run advertised force-unlock command");
        assert_success(&unlocked);
        self.assert_unlocked();
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).expect("read state file")).expect("parse state JSON")
}

fn output_text(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(output: &Output) {
    assert_eq!(output.status.code(), Some(0), "{}", output_text(output));
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("panicked at"),
        "successful command must not panic:\n{}",
        output_text(output),
    );
}

fn panic_message(operation: &str, address: &str) -> String {
    format!("CARINA_MOCK_PANIC_FOR requested panic for {operation}:{address}")
}

fn assert_panic(output: &Output, operation: &str, address: &str) {
    assert_eq!(
        output.status.code(),
        Some(101),
        "provider panic must retain exit code 101:\n{}",
        output_text(output),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.matches(&panic_message(operation, address)).count(),
        1,
        "the requested panic must be reported exactly once:\n{}",
        output_text(output),
    );
    assert_eq!(
        stderr.matches("panicked at").count(),
        1,
        "unwinding must not cause a second panic:\n{}",
        output_text(output),
    );
}

fn assert_unsaved(output: &Output, operation: &str, address: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let diagnostic = stderr.replace(&panic_message(operation, address), "");
    for required in ["could not be confirmed as saved", operation, address] {
        assert!(
            diagnostic.contains(required),
            "unsaved-operation diagnostic must contain {required:?}:\n{}",
            output_text(output),
        );
    }
}

fn row<'a>(state: &'a Value, address: &str) -> &'a Value {
    state["resources"]
        .as_array()
        .expect("state resource rows")
        .iter()
        .find(|row| {
            row["provider"] == "mock"
                && row["resource_type"]
                    .as_str()
                    .zip(row["identity"].as_str())
                    .is_some_and(|(kind, identity)| format!("{kind}.{identity}") == address)
        })
        .unwrap_or_else(|| panic!("missing state row for {address}:\n{state:#}"))
}

fn applied<'a>(state: &'a Value, address: &str) -> &'a Value {
    let row = row(state, address);
    assert_eq!(row["current"]["kind"], "applied", "{address}:\n{row:#}");
    assert!(
        row["current"]["identifier"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "applied row must have an identifier:\n{row:#}",
    );
    row
}

fn assert_unknown_create(state: &Value, address: &str) {
    let row = row(state, address);
    assert_eq!(row["current"]["kind"], "create_outcome_unknown", "{row:#}");
    assert!(
        row["current"]["started_at"]
            .as_str()
            .is_some_and(|started| !started.is_empty()),
        "unanswered create must retain its start time:\n{row:#}",
    );
}

#[test]
fn apply_refresh_panic_releases_lock_before_any_change() {
    let scenario = Scenario::seeded();
    scenario.write_main(A_NEW);
    let before = fs::read(&scenario.state).unwrap();
    let provider_before = fs::read(&scenario.mock_state).unwrap();

    scenario.panic(APPLY, "read", A);

    assert_eq!(fs::read(&scenario.state).unwrap(), before);
    assert_eq!(fs::read(&scenario.mock_state).unwrap(), provider_before);
    scenario.assert_unlocked();
    scenario.success(APPLY);
    assert_eq!(
        applied(&read_json(&scenario.state), A)["current"]["attributes"]["comment"],
        "new",
    );
}

#[test]
fn state_refresh_read_panic_releases_lock() {
    let scenario = Scenario::seeded();
    let before = fs::read(&scenario.state).unwrap();
    let provider_before = fs::read(&scenario.mock_state).unwrap();

    scenario.panic(&["state", "refresh", "."], "read", A);

    assert_eq!(fs::read(&scenario.state).unwrap(), before);
    assert_eq!(fs::read(&scenario.mock_state).unwrap(), provider_before);
    scenario.assert_unlocked();
    scenario.success(APPLY);
}

#[test]
fn destroy_refresh_panic_releases_lock() {
    let scenario = Scenario::seeded();
    let before = fs::read(&scenario.state).unwrap();
    let provider_before = fs::read(&scenario.mock_state).unwrap();

    scenario.panic(DESTROY, "read", A);

    assert_eq!(fs::read(&scenario.state).unwrap(), before);
    assert_eq!(fs::read(&scenario.mock_state).unwrap(), provider_before);
    scenario.assert_unlocked();
    scenario.success(DESTROY);
    assert!(
        read_json(&scenario.mock_state)["states"]
            .as_object()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn dependent_create_panic_keeps_completed_create_and_unknown_record_and_releases_lock() {
    let scenario = Scenario::new(&format!("{A_OLD}{DEPENDENT_B}"));

    scenario.panic(APPLY, "create", B);

    let entry = read_json(&scenario.project.path().join("create-entry.json"));
    assert_eq!(
        applied(&entry, A)["current"]["attributes"]["comment"],
        "old"
    );
    assert_unknown_create(&entry, B);
    let state = read_json(&scenario.state);
    assert_eq!(state["resources"].as_array().unwrap().len(), 2);
    let a = applied(&state, A);
    assert_eq!(a["current"]["attributes"]["comment"], "old");
    assert_unknown_create(&state, B);
    let provider = read_json(&scenario.mock_state);
    let objects = provider["states"].as_object().unwrap();
    assert_eq!(objects.len(), 2, "both creates must be durable in the mock");
    let a_id = a["current"]["identifier"].as_str().unwrap();
    assert_eq!(objects[a_id]["name"], "a");
    assert!(
        objects
            .values()
            .any(|attrs| attrs["name"] == "b" && attrs["comment"] == "old")
    );
    scenario.assert_unlocked();
}

#[test]
fn update_panic_retains_lock_and_advertises_working_force_unlock() {
    let scenario = Scenario::seeded();
    let before = read_json(&scenario.state);
    let a_id = applied(&before, A)["current"]["identifier"]
        .as_str()
        .unwrap();
    scenario.write_main(A_NEW);

    let output = scenario.panic(APPLY, "update", A);

    assert_eq!(
        read_json(&scenario.mock_state)["states"][a_id]["comment"],
        "new"
    );
    assert_eq!(applied(&read_json(&scenario.state), A), applied(&before, A));
    scenario.assert_unsaved_and_force_unlock(&output, "update", A);
}

#[test]
fn delete_panic_retains_lock_and_advertises_working_force_unlock() {
    let scenario = Scenario::seeded();
    let before = read_json(&scenario.state);

    let output = scenario.panic(DESTROY, "delete", A);

    assert!(
        read_json(&scenario.mock_state)["states"]
            .as_object()
            .unwrap()
            .is_empty()
    );
    assert_eq!(applied(&read_json(&scenario.state), A), applied(&before, A));
    scenario.assert_unsaved_and_force_unlock(&output, "delete", A);
}

#[test]
fn parallel_delete_panic_keeps_lock_after_another_delete_is_checkpointed() {
    let scenario = Scenario::new(&format!(
        "{A_OLD}let b = mock.test.resource {{ name = 'b' }}\n"
    ));
    scenario.success(APPLY);

    let output = scenario
        .command(&["destroy", "--auto-approve", "--parallelism", "2", "."])
        .env("CARINA_MOCK_PANIC_FOR", format!("delete:{B}"))
        .env("CARINA_MOCK_DELETE_DELAY_MS_FOR", B)
        .env("CARINA_MOCK_DELETE_DELAY_MS", "1500")
        .output()
        .expect("run parallel destroy with a delayed delete panic");

    assert_panic(&output, "delete", B);
    let state = read_json(&scenario.state);
    assert!(
        state["resources"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["identity"] != "a"),
        "a's completion must be checkpointed while b is in flight:\n{state:#}"
    );
    scenario.assert_unsaved_and_force_unlock(&output, "delete", B);
}

#[test]
fn dependent_create_panic_preserves_saved_update_and_releases_lock() {
    let scenario = Scenario::seeded();
    scenario.write_main(&format!("{A_NEW}{DEPENDENT_B}"));

    scenario.panic(APPLY, "create", B);

    let entry = read_json(&scenario.project.path().join("create-entry.json"));
    assert_eq!(
        applied(&entry, A)["current"]["attributes"]["comment"],
        "new"
    );
    assert_unknown_create(&entry, B);
    let state = read_json(&scenario.state);
    assert_eq!(state["resources"].as_array().unwrap().len(), 2);
    let a = applied(&state, A);
    assert_eq!(a["current"]["attributes"]["comment"], "new");
    assert_unknown_create(&state, B);
    let provider = read_json(&scenario.mock_state);
    let objects = provider["states"].as_object().unwrap();
    assert_eq!(objects.len(), 2);
    let a_id = a["current"]["identifier"].as_str().unwrap();
    assert_eq!(objects[a_id]["comment"], "new");
    assert!(
        objects
            .values()
            .any(|attrs| attrs["name"] == "b" && attrs["comment"] == "new")
    );
    scenario.assert_unlocked();
}

#[test]
fn saved_plan_read_panic_releases_lock_before_any_change() {
    let scenario = Scenario::seeded();
    scenario.write_main(A_NEW);
    scenario.success(&["plan", ".", "--out", "p.plan"]);
    assert!(scenario.project.path().join("p.plan").is_file());
    let before = fs::read(&scenario.state).unwrap();
    let provider_before = fs::read(&scenario.mock_state).unwrap();

    scenario.panic(&["apply", "p.plan", "--auto-approve"], "read", A);

    assert_eq!(fs::read(&scenario.state).unwrap(), before);
    assert_eq!(fs::read(&scenario.mock_state).unwrap(), provider_before);
    scenario.assert_unlocked();
}

#[test]
fn unlocked_update_panic_names_unsaved_operation_without_force_unlock() {
    let scenario = Scenario::seeded();
    let before = read_json(&scenario.state);
    let a_id = applied(&before, A)["current"]["identifier"]
        .as_str()
        .unwrap();
    scenario.write_main(A_NEW);

    let output = scenario.panic(
        &["apply", "--auto-approve", "--lock=false", "."],
        "update",
        A,
    );

    assert_eq!(
        read_json(&scenario.mock_state)["states"][a_id]["comment"],
        "new"
    );
    assert_eq!(applied(&read_json(&scenario.state), A), applied(&before, A));
    scenario.assert_unlocked();
    assert_unsaved(&output, "update", A);
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("force-unlock"),
        "unlocked apply must not advertise force-unlock:\n{}",
        output_text(&output),
    );
}
