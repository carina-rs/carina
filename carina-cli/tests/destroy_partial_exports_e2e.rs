//! CLI-level regression coverage for exports after partial destroy.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use carina_state::{DeposedInstance, DeposedKey, StateFile, load_state};
use tempfile::TempDir;

const INDEPENDENT_RESOURCES: &str = r#"let first = mock.test.resource {
  name = "first"
}

let second = mock.test.resource {
  name = "second"
}
"#;

const DEPENDENT_RESOURCES: &str = r#"let first = mock.test.resource {
  name = "first"
}

let second = mock.test.resource {
  name = "second"
  comment = first.identifier
}
"#;

struct ProjectFixture {
    _temp: TempDir,
    project: PathBuf,
    state_path: PathBuf,
    mock_state_path: PathBuf,
}

impl ProjectFixture {
    fn new(resources: &str) -> Self {
        let temp = tempfile::tempdir().expect("create destroy fixture");
        let project = temp.path().to_path_buf();
        fs::write(
            project.join("backend.crn"),
            "backend local { path = 'carina.state.json' }\n",
        )
        .expect("write backend configuration");
        fs::write(project.join("providers.crn"), "provider mock {}\n")
            .expect("write provider configuration");
        fs::write(project.join("main.crn"), resources).expect("write resource configuration");
        fs::write(
            project.join("exports.crn"),
            r#"exports {
  first_id: String = first.identifier
  second_id: String = second.identifier
}
"#,
        )
        .expect("write export configuration");

        Self {
            state_path: project.join("carina.state.json"),
            mock_state_path: project.join("mock-provider-state.json"),
            project,
            _temp: temp,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state_path)
            .env_remove("CARINA_MOCK_DELETE_FAIL_FOR")
            .env_remove("CARINA_MOCK_DELETE_FAIL_IDENTIFIER");
        command
    }

    fn keep_only_first_in_config(&self) {
        fs::write(
            self.project.join("main.crn"),
            "let first = mock.test.resource { name = 'first' }\n",
        )
        .expect("write first resource configuration");
        fs::write(
            self.project.join("exports.crn"),
            "exports { first_id: String = first.identifier }\n",
        )
        .expect("write first export configuration");
    }

    fn remove_second_from_config(&self) {
        self.keep_only_first_in_config();
        fs::write(
            self.project.join("removed.crn"),
            "removed { from = mock.test.resource 'second' }\n",
        )
        .expect("write removed block");
    }

    fn init_and_apply(&self, names: &[&str]) -> StateFile {
        let init = self
            .command()
            .args(["init", "."])
            .output()
            .expect("run carina init");
        assert_success("carina init", &init);

        let apply = self
            .command()
            .args(["apply", ".", "--auto-approve"])
            .output()
            .expect("run carina apply");
        assert_success("carina apply", &apply);

        let state = self.written_state();
        assert_eq!(state.resources().len(), names.len());
        assert_eq!(state.exports.len(), names.len());
        for &name in names {
            assert!(state.find_resource("mock", "test.resource", name).is_some());
            let export_name = format!("{name}_id");
            let value = state
                .exports
                .get(&export_name)
                .expect("apply must persist the identifier export")
                .as_json()
                .as_str()
                .expect("resource identifier export must be a string");
            assert!(!value.is_empty(), "export {export_name} must be non-empty");
        }
        state
    }

    fn destroy(&self, controls: &[(&str, &str)]) -> Output {
        self.command()
            .args(["destroy", ".", "--auto-approve", "--parallelism", "2"])
            .envs(controls.iter().copied())
            .output()
            .expect("run carina destroy")
    }

    fn mock_state(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(&self.mock_state_path).expect("read mock provider state"))
            .expect("decode mock provider state")
    }

    fn write_mock_state(&self, state: &serde_json::Value) {
        fs::write(
            &self.mock_state_path,
            serde_json::to_vec_pretty(state).unwrap(),
        )
        .expect("write mock provider state");
    }

    fn add_deposed_generation(&self) -> (String, String) {
        let mut state = self.written_state();
        let mut row = state
            .find_resource("mock", "test.resource", "first")
            .expect("applied first resource")
            .clone();
        let current_identifier = row.identifier().unwrap().as_str().to_owned();
        let deposed_identifier = format!("{current_identifier}-deposed");
        let mut provider = self.mock_state();
        let attributes = provider["states"][&current_identifier]
            .as_object()
            .expect("current mock object")
            .clone();
        provider["states"][&deposed_identifier] = serde_json::Value::Object(attributes.clone());
        self.write_mock_state(&provider);

        row.deposed.push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            deposed_identifier.clone(),
            None,
            attributes,
            Default::default(),
        ));
        state.upsert_resource(row).expect("add deposed generation");
        fs::write(&self.state_path, serde_json::to_vec_pretty(&state).unwrap())
            .expect("write state with deposed generation");
        (current_identifier, deposed_identifier)
    }

    fn written_state(&self) -> StateFile {
        load_state(&fs::read_to_string(&self.state_path).expect("read persisted state"))
            .expect("persisted state must deserialize")
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\n{}",
        output_text(output),
    );
}

fn assert_delete_failure(output: &Output, target: &str) {
    let text = output_text(output);
    assert!(
        !output.status.success(),
        "carina destroy unexpectedly succeeded\n{text}",
    );
    assert!(
        text.contains(&format!(
            "CARINA_MOCK_DELETE_FAIL_FOR requested delete failure for {target}"
        )),
        "destroy must reach the injected delete failure\n{text}",
    );
}

#[test]
fn destroy_partial_failure_preserves_all_exports_until_successful_retry() {
    let fixture = ProjectFixture::new(INDEPENDENT_RESOURCES);
    let before = fixture.init_and_apply(&["first", "second"]);

    let failed = fixture.destroy(&[("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.second")]);
    assert_delete_failure(&failed, "test.resource.second");

    let partial = fixture.written_state();
    assert!(
        partial
            .find_resource("mock", "test.resource", "first")
            .is_none(),
        "the successful delete must remove its row",
    );
    assert!(
        partial
            .find_resource("mock", "test.resource", "second")
            .is_some(),
        "the failed delete must retain its row",
    );
    assert_eq!(partial.resources().len(), 1);
    assert_eq!(partial.exports, before.exports);

    let retry = fixture.destroy(&[]);
    assert_success("carina destroy retry", &retry);

    let finished = fixture.written_state();
    assert!(finished.resources().is_empty());
    assert!(finished.exports.is_empty());
}

#[test]
fn destroy_preserves_all_exports_when_a_dependency_delete_is_skipped() {
    let fixture = ProjectFixture::new(DEPENDENT_RESOURCES);
    let before = fixture.init_and_apply(&["first", "second"]);

    let failed = fixture.destroy(&[("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.second")]);
    assert_delete_failure(&failed, "test.resource.second");
    let text = output_text(&failed);
    assert!(
        text.contains("0 succeeded, 1 failed, 1 skipped"),
        "the dependency delete must be skipped after its dependent fails\n{text}",
    );

    let after = fixture.written_state();
    assert_eq!(after.resources().len(), 2);
    for name in ["first", "second"] {
        assert!(
            after.find_resource("mock", "test.resource", name).is_some(),
            "the failed dependent and skipped dependency must retain their rows",
        );
    }
    assert_eq!(after.exports, before.exports);
}

#[test]
fn destroy_clears_exports_when_all_deletes_succeed() {
    let fixture = ProjectFixture::new(INDEPENDENT_RESOURCES);
    fixture.init_and_apply(&["first", "second"]);

    let output = fixture.destroy(&[]);
    assert_success("carina destroy", &output);

    let state = fixture.written_state();
    assert!(state.resources().is_empty());
    assert!(state.exports.is_empty());
}

#[test]
fn destroy_keeps_exports_when_only_the_deposed_generation_fails() {
    assert_single_generation_failure(true);
}

#[test]
fn destroy_keeps_exports_when_only_the_current_generation_fails() {
    assert_single_generation_failure(false);
}

fn assert_single_generation_failure(fail_deposed: bool) {
    let fixture = ProjectFixture::new(INDEPENDENT_RESOURCES);
    fixture.keep_only_first_in_config();
    let before = fixture.init_and_apply(&["first"]);
    let (current_identifier, deposed_identifier) = fixture.add_deposed_generation();
    assert_ne!(current_identifier, deposed_identifier);
    let failed_identifier = if fail_deposed {
        &deposed_identifier
    } else {
        &current_identifier
    };

    let failed = fixture.destroy(&[
        ("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.first"),
        ("CARINA_MOCK_DELETE_FAIL_IDENTIFIER", failed_identifier),
    ]);
    assert_delete_failure(&failed, "test.resource.first");
    let text = output_text(&failed);
    assert!(
        text.contains("1 succeeded, 1 failed"),
        "exactly one generation must fail\n{text}",
    );
    assert!(
        text.contains(&format!(
            "requested delete failure for test.resource.first ({failed_identifier})"
        )),
        "the selected generation must reach the injected failure\n{text}",
    );

    let partial = fixture.written_state();
    assert_eq!(partial.resources().len(), 1);
    assert_eq!(partial.exports, before.exports);
    let row = partial
        .find_resource("mock", "test.resource", "first")
        .expect("failed generation must remain in state");
    if fail_deposed {
        assert!(!row.has_current_instance());
        assert_eq!(row.deposed.len(), 1);
        assert_eq!(row.deposed[0].identifier, deposed_identifier);
    } else {
        assert_eq!(row.identifier().unwrap().as_str(), current_identifier);
        assert!(row.deposed.is_empty());
    }

    let retry = fixture.destroy(&[]);
    assert_success("carina destroy retry", &retry);
    let finished = fixture.written_state();
    assert!(finished.resources().is_empty());
    assert!(finished.exports.is_empty());
}

#[test]
fn destroy_with_deletes_and_removed_block_clears_exports() {
    let fixture = ProjectFixture::new(INDEPENDENT_RESOURCES);
    fixture.init_and_apply(&["first", "second"]);
    fixture.remove_second_from_config();

    let output = fixture.destroy(&[]);
    assert_success("carina destroy", &output);
    let text = output_text(&output);
    assert!(
        text.contains("Destroy complete! 1 resources destroyed, 1 removed from state."),
        "first must be deleted and second must be removed from state\n{text}",
    );
    assert!(
        text.contains("Plan: 1 to destroy, 1 to remove from state."),
        "{text}"
    );
    let state = fixture.written_state();
    assert!(state.resources().is_empty());
    assert!(state.exports.is_empty());
}

#[test]
fn destroy_with_removed_block_and_failed_delete_keeps_exports() {
    let fixture = ProjectFixture::new(INDEPENDENT_RESOURCES);
    let before = fixture.init_and_apply(&["first", "second"]);
    fixture.remove_second_from_config();

    let failed = fixture.destroy(&[("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.first")]);
    assert_delete_failure(&failed, "test.resource.first");
    let text = output_text(&failed);
    assert!(text.contains("0 succeeded, 1 failed"), "{text}");

    let state = fixture.written_state();
    assert_eq!(state.resources().len(), 1);
    assert!(
        state
            .find_resource("mock", "test.resource", "first")
            .is_some()
    );
    assert!(
        state
            .find_resource("mock", "test.resource", "second")
            .is_none()
    );
    assert_eq!(state.exports, before.exports);
}

#[test]
fn destroy_clears_exports_when_one_resource_is_already_gone() {
    let fixture = ProjectFixture::new(INDEPENDENT_RESOURCES);
    let before = fixture.init_and_apply(&["first", "second"]);
    let identifier = before
        .find_resource("mock", "test.resource", "second")
        .unwrap()
        .identifier()
        .unwrap()
        .as_str();
    let mut provider = fixture.mock_state();
    assert!(
        provider["states"]
            .as_object_mut()
            .unwrap()
            .remove(identifier)
            .is_some()
    );
    fixture.write_mock_state(&provider);

    let output = fixture.destroy(&[]);
    assert_success("carina destroy", &output);
    let text = output_text(&output);
    for expected in [
        "Plan: 1 to destroy, 1 to remove from state.",
        "Removed mock.test.resource second from state: resource no longer exists",
        "Destroy complete! 1 resources destroyed, 1 removed from state.",
    ] {
        assert!(text.contains(expected), "missing {expected:?}\n{text}");
    }
    let state = fixture.written_state();
    assert!(state.resources().is_empty());
    assert!(state.exports.is_empty());
}
