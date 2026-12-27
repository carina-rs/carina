//! CLI-level regression coverage for exports after partial destroy.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use carina_state::{StateFile, load_state};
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
            .env_remove("CARINA_MOCK_DELETE_FAIL_FOR");
        command
    }

    fn init_and_apply(&self) -> StateFile {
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
        assert_eq!(state.resources().len(), 2);
        for name in ["first", "second"] {
            assert!(state.find_resource("mock", "test.resource", name).is_some());
        }
        assert_eq!(state.exports.len(), 2);
        for name in ["first_id", "second_id"] {
            let value = state
                .exports
                .get(name)
                .expect("apply must persist both exports")
                .as_json()
                .as_str()
                .expect("resource identifier export must be a string");
            assert!(!value.is_empty(), "export {name} must be non-empty");
        }
        state
    }

    fn destroy(&self, fail_for: Option<&str>) -> Output {
        let mut command = self.command();
        command.args(["destroy", ".", "--auto-approve", "--parallelism", "2"]);
        if let Some(target) = fail_for {
            command.env("CARINA_MOCK_DELETE_FAIL_FOR", target);
        }
        command.output().expect("run carina destroy")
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

fn assert_delete_failure(output: &Output) {
    let text = output_text(output);
    assert!(
        !output.status.success(),
        "carina destroy unexpectedly succeeded\n{text}",
    );
    assert!(
        text.contains(
            "CARINA_MOCK_DELETE_FAIL_FOR requested delete failure for test.resource.second"
        ),
        "destroy must reach the injected delete failure\n{text}",
    );
}

#[test]
fn destroy_partial_failure_preserves_all_exports_until_successful_retry() {
    let fixture = ProjectFixture::new(INDEPENDENT_RESOURCES);
    let before = fixture.init_and_apply();

    let failed = fixture.destroy(Some("test.resource.second"));
    assert_delete_failure(&failed);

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

    let retry = fixture.destroy(None);
    assert_success("carina destroy retry", &retry);

    let finished = fixture.written_state();
    assert!(finished.resources().is_empty());
    assert!(finished.exports.is_empty());
}

#[test]
fn destroy_preserves_all_exports_when_a_dependency_delete_is_skipped() {
    let fixture = ProjectFixture::new(DEPENDENT_RESOURCES);
    let before = fixture.init_and_apply();

    let failed = fixture.destroy(Some("test.resource.second"));
    assert_delete_failure(&failed);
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
    fixture.init_and_apply();

    let output = fixture.destroy(None);
    assert_success("carina destroy", &output);

    let state = fixture.written_state();
    assert!(state.resources().is_empty());
    assert!(state.exports.is_empty());
}
