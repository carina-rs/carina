//! CLI-level regression coverage for destroy ordering through wait bindings.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use carina_state::{DeposedInstance, DeposedKey, ResourceState, StateFile, load_state};
use tempfile::TempDir;

const DELETE_DELAY_MS: &str = "1500";

fn absolute_binding(name: &str) -> carina_core::resource::AbsoluteBindingAddress {
    carina_core::resource::absolute_binding_address_for_test(name)
}

struct Scenario {
    _tmp: TempDir,
    project: PathBuf,
    state_path: PathBuf,
    mock_state_path: PathBuf,
    delete_log_path: PathBuf,
}

impl Scenario {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().to_path_buf();
        Self {
            state_path: project.join("carina.state.json"),
            mock_state_path: project.join("mock-state.json"),
            delete_log_path: project.join("delete.log"),
            project,
            _tmp: tmp,
        }
    }

    fn write_config(&self) {
        self.write_config_with_cert_name("cert");
    }

    fn write_distribution_config(&self) {
        fs::write(
            self.project.join("main.crn"),
            format!(
                r#"backend local {{ path = "{}" }}
provider mock {{}}

let cert = mock.test.resource {{
  name = "cert"
  comment = "ready"
}}

let cert_issued = wait cert {{
  until = cert.comment == "ready"
}}

let distribution = mock.test.resource {{
  name = "distribution"
  comment = cert_issued.comment
}}
"#,
                self.state_path.display()
            ),
        )
        .unwrap();
    }

    fn write_single_resource_config(&self) {
        fs::write(
            self.project.join("main.crn"),
            format!(
                r#"backend local {{ path = "{}" }}
provider mock {{}}

let main = mock.test.resource {{
  name = "main"
  status = "ACTIVE"
}}
"#,
                self.state_path.display()
            ),
        )
        .unwrap();
    }

    fn write_config_with_cert_name(&self, cert_name: &str) {
        fs::write(
            self.project.join("main.crn"),
            format!(
                r#"backend local {{ path = "{}" }}
provider mock {{}}

let cert = mock.test.resource {{
  name = "{cert_name}"
  status = "ISSUED"
}}

let cert_issued = wait cert {{
  until = cert.status == "ISSUED"
}}

let lst = mock.test.resource {{
  name = "lst"
  upstream = cert_issued.id
}}
"#,
                self.state_path.display()
            ),
        )
        .unwrap();
    }

    fn init(&self) {
        let output = carina(&self.project)
            .args(["init", "."])
            .output()
            .expect("failed to execute carina init");
        assert_success("carina init", &output);
    }

    fn seed_carina_state(&self) {
        self.seed_carina_state_with_cert_name("cert");
    }

    fn seed_carina_state_with_cert_name(&self, cert_name: &str) {
        let mut state = StateFile::new();
        let mut cert =
            ResourceState::try_applied("test.resource", "cert", "mock", "cert-provider-id")
                .expect("fixture identifier is non-empty")
                .with_attribute("name", serde_json::json!(cert_name))
                .with_attribute("id", serde_json::json!("cert-id"))
                .with_attribute("status", serde_json::json!("ISSUED"));
        cert.binding = Some(absolute_binding("cert"));
        state
            .upsert_resource(cert)
            .expect("test state setup must be valid");

        let mut lst = ResourceState::try_applied("test.resource", "lst", "mock", "lst-provider-id")
            .expect("fixture identifier is non-empty")
            .with_attribute("name", serde_json::json!("lst"))
            .with_attribute("id", serde_json::json!("lst-id"))
            .with_attribute("upstream", serde_json::json!("cert-id"));
        lst.binding = Some(absolute_binding("lst"));
        lst.dependency_bindings =
            carina_core::resource::PersistedDestroyDependencies::decode_persisted(
                [
                    carina_core::resource::ResolvedResourceId::with_provider_identity(
                        "mock",
                        "test.resource",
                        "cert",
                        None,
                    ),
                ]
                .into_iter()
                .collect(),
            )
            .map(carina_core::resource::StateDestroyDependencies::without_recorded_kinds)
            .unwrap();
        state
            .upsert_resource(lst)
            .expect("test state setup must be valid");

        fs::write(
            &self.state_path,
            carina_core::utils::pretty_with_newline(&state).unwrap(),
        )
        .unwrap();
    }

    fn seed_mock_provider_state(&self) {
        self.seed_mock_provider_state_with_cert_name("cert");
    }

    fn seed_mock_provider_state_with_cert_name(&self, cert_name: &str) {
        let provider_state = serde_json::json!({"version": 3, "states": {
            "cert-provider-id": {
                "name": cert_name,
                "id": "cert-id",
                "status": "ISSUED"
            },
            "lst-provider-id": {
                "name": "lst",
                "id": "lst-id",
                "upstream": "cert-id"
            }
        }});
        fs::write(
            &self.mock_state_path,
            carina_core::utils::pretty_with_newline(&provider_state).unwrap(),
        )
        .unwrap();
    }

    fn seed_single_resource_state_with_deposed(&self) {
        let mut state = StateFile::new();
        let mut main = ResourceState::try_applied("test.resource", "main", "mock", "main-current")
            .expect("fixture identifier is non-empty")
            .with_attribute("name", serde_json::json!("main"))
            .with_attribute("id", serde_json::json!("main-current"))
            .with_attribute("status", serde_json::json!("ACTIVE"));
        main.binding = Some(absolute_binding("main"));
        main.deposed.push(DeposedInstance::from_persisted_json(
            DeposedKey::new_unique(),
            "main-old".to_string(),
            None,
            HashMap::from([
                ("name".to_string(), serde_json::json!("main-old")),
                ("id".to_string(), serde_json::json!("main-old")),
                ("status".to_string(), serde_json::json!("STALE")),
            ]),
            Default::default(),
        ));
        state
            .upsert_resource(main)
            .expect("test state setup must be valid");

        fs::write(
            &self.state_path,
            carina_core::utils::pretty_with_newline(&state).unwrap(),
        )
        .unwrap();
    }

    fn seed_single_mock_provider_state(&self) {
        let provider_state = serde_json::json!({"version": 3, "states": {
            "main-current": {
                "name": "main",
                "id": "main-current",
                "status": "ACTIVE"
            }
        }});
        fs::write(
            &self.mock_state_path,
            carina_core::utils::pretty_with_newline(&provider_state).unwrap(),
        )
        .unwrap();
    }

    fn destroy(&self) -> Output {
        carina(&self.project)
            .args([
                "destroy",
                "--auto-approve",
                ".",
                "--lock=false",
                "--parallelism",
                "8",
            ])
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state_path)
            .env("CARINA_MOCK_DELETE_LOG", &self.delete_log_path)
            .env("CARINA_MOCK_DELETE_DELAY_MS_FOR", "test.resource.lst")
            .env("CARINA_MOCK_DELETE_DELAY_MS", DELETE_DELAY_MS)
            .output()
            .expect("failed to execute carina destroy")
    }

    fn apply(&self) -> Output {
        carina(&self.project)
            .args(["apply", "--auto-approve", ".", "--lock=false"])
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state_path)
            .output()
            .expect("failed to execute carina apply")
    }

    fn destroy_distribution(&self) -> Output {
        carina(&self.project)
            .args([
                "destroy",
                "--auto-approve",
                ".",
                "--lock=false",
                "--parallelism",
                "8",
            ])
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state_path)
            .env("CARINA_MOCK_DELETE_LOG", &self.delete_log_path)
            .env(
                "CARINA_MOCK_DELETE_DELAY_MS_FOR",
                "test.resource.distribution",
            )
            .env("CARINA_MOCK_DELETE_DELAY_MS", DELETE_DELAY_MS)
            .output()
            .expect("failed to execute carina destroy")
    }

    fn destroy_failing_deposed_identifier(&self) -> Output {
        carina(&self.project)
            .args([
                "destroy",
                "--auto-approve",
                ".",
                "--lock=false",
                "--parallelism",
                "8",
            ])
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state_path)
            .env("CARINA_MOCK_DELETE_LOG", &self.delete_log_path)
            .env("CARINA_MOCK_DELETE_FAIL_FOR", "test.resource.main")
            .env("CARINA_MOCK_DELETE_FAIL_IDENTIFIER", "main-old")
            .output()
            .expect("failed to execute carina destroy")
    }

    fn destroy_with_timed_out_dependency(&self) -> Output {
        carina(&self.project)
            .args([
                "destroy",
                "--auto-approve",
                ".",
                "--lock=false",
                "--parallelism",
                "8",
            ])
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state_path)
            .env("CARINA_MOCK_DELETE_LOG", &self.delete_log_path)
            .env("CARINA_MOCK_DELETE_TIMEOUT_FOR", "test.resource.lst")
            .output()
            .expect("failed to execute carina destroy")
    }

    fn delete_log(&self) -> Vec<String> {
        fs::read_to_string(&self.delete_log_path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn written_state(&self) -> StateFile {
        load_state(&fs::read_to_string(&self.state_path).unwrap())
            .expect("written state should deserialize")
    }
}

#[test]
fn destroy_wait_ordering_uses_wait_target_binding_not_resource_name() {
    let scenario = Scenario::new();
    scenario.write_config_with_cert_name("primary-cert");
    scenario.init();
    scenario.seed_carina_state_with_cert_name("primary-cert");
    scenario.seed_mock_provider_state_with_cert_name("primary-cert");

    let output = scenario.destroy();
    assert_success("carina destroy", &output);

    let delete_log = scenario.delete_log();
    let lst_pos = delete_log
        .iter()
        .position(|entry| entry == "test.resource.lst")
        .expect("delete log should contain lst");
    let cert_pos = delete_log
        .iter()
        .position(|entry| entry == "test.resource.cert")
        .expect("delete log should contain cert identity");

    assert!(
        lst_pos < cert_pos,
        "destroy must delete lst before cert even when cert's resource name differs from its binding; delete log: {delete_log:?}"
    );
}

fn carina(project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    command
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE");
    command
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn assert_failure(label: &str, output: &Output) {
    assert!(
        !output.status.success(),
        "{label} unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn destroy_wait_ordering_deletes_dependent_before_wait_target() {
    let scenario = Scenario::new();
    scenario.write_config();
    scenario.init();
    scenario.seed_carina_state();
    scenario.seed_mock_provider_state();

    let output = scenario.destroy();
    assert_success("carina destroy", &output);

    let delete_log = scenario.delete_log();
    let lst_pos = delete_log
        .iter()
        .position(|entry| entry == "test.resource.lst")
        .expect("delete log should contain lst");
    let cert_pos = delete_log
        .iter()
        .position(|entry| entry == "test.resource.cert")
        .expect("delete log should contain cert");

    assert!(
        lst_pos < cert_pos,
        "destroy must delete lst before cert when lst depends on wait binding cert_issued; delete log: {delete_log:?}"
    );
}

#[test]
fn apply_persists_wait_dependency_as_managed_target_and_destroy_uses_it() {
    let scenario = Scenario::new();
    scenario.write_distribution_config();
    scenario.init();

    let apply = scenario.apply();
    assert_success("carina apply", &apply);

    let raw_state = fs::read_to_string(&scenario.state_path).expect("read state after apply");
    let state: serde_json::Value =
        serde_json::from_str(&raw_state).expect("state after apply is valid JSON");
    let distribution = state["resources"]
        .as_array()
        .expect("state resources are an array")
        .iter()
        .find(|row| row["identity"] == "distribution")
        .expect("distribution row is persisted");
    assert_eq!(
        distribution["dependency_bindings"],
        serde_json::json!([{
            "provider": "mock",
            "resource_type": "test.resource",
            "identity": "cert",
            "kind": "Value"
        }]),
        "the wait must be flattened to its managed certificate row"
    );
    assert!(
        !raw_state.contains("__wait"),
        "synthetic wait IDs must never enter persisted state: {raw_state}"
    );

    let destroy = scenario.destroy_distribution();
    assert_success("carina destroy", &destroy);
    let delete_log = scenario.delete_log();
    let distribution_pos = delete_log
        .iter()
        .position(|entry| entry == "test.resource.distribution")
        .expect("delete log should contain distribution");
    let cert_pos = delete_log
        .iter()
        .position(|entry| entry == "test.resource.cert")
        .expect("delete log should contain cert");
    assert!(
        distribution_pos < cert_pos,
        "destroy must delete distribution before its projected certificate dependency: {delete_log:?}"
    );
}

#[test]
fn destroy_timeout_fails_and_skips_dependency_as_dependent_failed() {
    let scenario = Scenario::new();
    scenario.write_config();
    scenario.init();
    scenario.seed_carina_state();
    scenario.seed_mock_provider_state();

    let output = scenario.destroy_with_timed_out_dependency();
    assert_failure("carina destroy", &output);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("✗ Delete mock.test.resource lst")
            && stderr.contains("Operation timed out"),
        "timed-out delete should be identified with its detail on stderr; stderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("✗ Delete mock.test.resource lst")
            && !stdout.contains("Operation timed out"),
        "timed-out delete must not be duplicated on stdout; stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("skipped (dependent lst failed)"),
        "the timed-out resource's dependency should be skipped; stdout:\n{stdout}"
    );
    assert!(
        !scenario.delete_log_path.exists(),
        "neither the timed-out delete nor its skipped dependency should be logged"
    );
}

#[test]
fn destroy_deletes_current_and_deposed_generation_and_removes_row() {
    let scenario = Scenario::new();
    scenario.write_single_resource_config();
    scenario.init();
    scenario.seed_single_resource_state_with_deposed();
    scenario.seed_single_mock_provider_state();

    let output = scenario.destroy();
    assert_success("carina destroy", &output);

    let delete_log = scenario.delete_log();
    assert_eq!(
        delete_log,
        vec![
            "test.resource.main".to_string(),
            "test.resource.main".to_string()
        ],
        "destroy should execute both current and deposed deletes"
    );
    assert!(
        scenario
            .written_state()
            .find_resource("mock", "test.resource", "main")
            .is_none(),
        "row should be removed after both generations delete successfully"
    );
}

#[test]
fn destroy_failed_deposed_delete_survives_after_current_delete_succeeds() {
    let scenario = Scenario::new();
    scenario.write_single_resource_config();
    scenario.init();
    scenario.seed_single_resource_state_with_deposed();
    scenario.seed_single_mock_provider_state();

    let output = scenario.destroy_failing_deposed_identifier();
    assert_failure("carina destroy", &output);

    let state = scenario.written_state();
    let row = state
        .find_resource("mock", "test.resource", "main")
        .expect("row shell should remain for failed deposed generation");
    assert!(
        row.identifier().is_none(),
        "successful current delete should still be applied to state"
    );
    assert_eq!(row.deposed.len(), 1);
    assert_eq!(row.deposed[0].identifier, "main-old");
}
