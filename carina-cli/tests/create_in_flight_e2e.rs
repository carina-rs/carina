use std::fs;
#[path = "support/mock_state.rs"]
mod mock_state;

use std::path::PathBuf;
use std::process::{Command, Output};

use carina_cli::commands::plan::PlanFile;
use carina_core::effect::UnresolvedSavedEffect as Effect;
use carina_state::StateFile;
use serde_json::Value;
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
    mock_state: PathBuf,
    provider_block: String,
}

#[cfg(unix)]
#[tokio::test]
async fn sigkill_during_resend_keeps_loaded_in_flight_row_and_plans_only_resume() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Child, Stdio};

    struct ReapChild(Child);
    impl Drop for ReapChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let scenario = Scenario::new(r#"let pending = mock.test.resource { name = "resend-pending" }"#);
    scenario.init();
    assert_failed(
        "leave unissued create in state",
        &scenario.apply_with_modes("pending", "resumed"),
    );
    let before = scenario.state_json();
    let original = only_current(&before).clone();
    assert_eq!(original["kind"], "create_in_flight");
    assert!(original["envelope"]["identifier"].is_null());

    let ready = scenario.project.join("resend.ready");
    let release = scenario.project.join("resend.release");
    let stderr = scenario.project.join("resend.stderr");
    let mut child = ReapChild(
        scenario
            .carina(&["apply", ".", "--auto-approve", "--lock=false"])
            .env("CARINA_MOCK_CREATE_MODE", "success")
            .env("CARINA_MOCK_RESUME_MODE", "resend")
            .env("CARINA_MOCK_CREATE_DELAY_MS", "60000")
            .env("CARINA_MOCK_CREATE_DELAY_MS_FOR", "test.resource.pending")
            .env("CARINA_MOCK_CREATE_READY_PATH", &ready)
            .env("CARINA_MOCK_CREATE_RELEASE_PATH", &release)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
            .spawn()
            .expect("spawn resend apply"),
    );
    while !ready.is_file() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "resend exited before provider readiness: {}",
            fs::read_to_string(&stderr).unwrap()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        only_current(&scenario.state_json()),
        &original,
        "resend must retain its loaded row before the provider answers"
    );
    child.0.kill().expect("SIGKILL resend apply");
    assert_eq!(child.0.wait().unwrap().signal(), Some(libc::SIGKILL));
    assert_eq!(
        only_current(&scenario.state_json()),
        &original,
        "SIGKILL during resend must preserve its in-flight token and timestamp"
    );

    for (refresh, file) in [
        (true, "after-resend-live.plan"),
        (false, "after-resend-cached.plan"),
    ] {
        let (output, plan, _) = scenario.save_plan(refresh, file);
        assert_success("plan after killed resend", &output);
        assert_resume_only(&plan);
        let rendered = String::from_utf8_lossy(&output.stdout);
        assert!(
            rendered.contains("resume create") && rendered.contains("(in flight since "),
            "{rendered}"
        );
    }
}

impl Scenario {
    fn new(resource: &str) -> Self {
        Self::new_with_provider(resource, "provider mock {}".to_string())
    }

    fn new_with_provider(resource: &str, provider_block: String) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let project = temp.path().to_path_buf();
        let scenario = Self {
            mock_state: project.join("mock-provider-state.json"),
            project,
            _temp: temp,
            provider_block,
        };
        scenario.write_config(resource);
        scenario
    }

    fn write_config(&self, resource: &str) {
        fs::write(
            self.project.join("main.crn"),
            format!(
                "backend local {{ path = \"carina.state.json\" }}\n\n{}\n\n{resource}\n",
                self.provider_block
            ),
        )
        .expect("write test configuration");
    }

    fn carina(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .args(args);
        command
    }

    fn init(&self) {
        let output = self
            .carina(&["init", "."])
            .output()
            .expect("run carina init");
        assert_success("carina init", &output);
    }

    fn init_accepting_egress(&self, provider_source: &std::path::Path) {
        let source = format!("file://{}", provider_source.display());
        let output = self
            .carina(&["init", ".", "--accept-egress", &source])
            .output()
            .expect("run carina init with egress consent");
        assert_success("carina init", &output);
    }

    fn apply_with_modes(&self, create: &str, resume: &str) -> Output {
        self.carina(&["apply", ".", "--auto-approve", "--lock=false"])
            .env("CARINA_MOCK_CREATE_MODE", create)
            .env("CARINA_MOCK_RESUME_MODE", resume)
            .output()
            .expect("run carina apply")
    }

    fn save_plan(&self, refresh: bool, file: &str) -> (Output, PlanFile, String) {
        let mut args = vec!["plan"];
        if !refresh {
            args.push("--refresh=false");
        }
        args.extend(["--out", file, "."]);
        let output = self.carina(&args).output().expect("run carina plan");
        let raw = fs::read_to_string(self.project.join(file)).expect("read saved plan");
        let plan = serde_json::from_str(&raw).expect("decode saved plan");
        (output, plan, raw)
    }

    fn state_json(&self) -> Value {
        serde_json::from_str(
            &fs::read_to_string(self.project.join("carina.state.json")).expect("read local state"),
        )
        .expect("decode local state")
    }

    fn write_state_json(&self, state: &Value) {
        fs::write(
            self.project.join("carina.state.json"),
            serde_json::to_vec_pretty(state).expect("encode local state"),
        )
        .expect("write local state");
    }

    fn mock_state_json(&self) -> Value {
        serde_json::from_str(
            &fs::read_to_string(&self.mock_state).expect("read mock provider state"),
        )
        .expect("decode mock provider state")
    }

    fn write_mock_state_json(&self, state: &Value) {
        fs::write(
            &self.mock_state,
            serde_json::to_vec_pretty(state).expect("encode mock provider state"),
        )
        .expect("write mock provider state");
    }
}

fn wasm_mock_path() -> Option<PathBuf> {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .to_path_buf();
    ["carina_provider_mock.wasm", "carina-provider-mock.wasm"]
        .into_iter()
        .map(|name| workspace.join("target/wasm32-wasip2/debug").join(name))
        .find(|path| path.is_file())
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn assert_failed(label: &str, output: &Output) {
    assert!(
        !output.status.success(),
        "{label} unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn combined_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn only_current(state: &Value) -> &Value {
    assert_eq!(state["version"], Value::from(StateFile::CURRENT_VERSION));
    &only_resource(state)["current"]
}

fn only_resource(state: &Value) -> &Value {
    let resources = state["resources"]
        .as_array()
        .expect("state resources must be an array");
    assert_eq!(resources.len(), 1, "fixture must write exactly one row");
    &resources[0]
}

fn assert_resume_only(plan: &PlanFile) {
    assert_resume_count(plan, 1);
}

fn assert_resume_count(plan: &PlanFile, expected: usize) {
    let resume_count = plan
        .plan
        .effects()
        .iter()
        .filter(|effect| matches!(effect, Effect::ResumeCreate { .. }))
        .count();
    let create_count = plan
        .plan
        .effects()
        .iter()
        .filter(|effect| matches!(effect, Effect::Create(_resource)))
        .count();
    assert_eq!(
        resume_count, expected,
        "in-flight state must plan the expected resumes"
    );
    assert_eq!(create_count, 0, "in-flight state must never plan a create");
}

fn exercise_saved_plan_removal_of_create(outcome_unknown: bool) {
    for refresh in [true, false] {
        let scenario = Scenario::new_with_provider(
            r#"let retired = mock.test.resource {
  name = "retired"
  directives { provider = east }
}"#,
            "provider mock {}\nlet east = provider mock {}".to_string(),
        );
        scenario.init();
        let current_kind = if outcome_unknown {
            assert_success(
                "initial successful apply",
                &scenario.apply_with_modes("success", "resumed"),
            );
            let mut state = scenario.state_json();
            state["resources"][0]["current"] = serde_json::json!({
                "kind": "create_outcome_unknown",
                "started_at": "2026-10-30T03:00:00Z"
            });
            scenario.write_state_json(&state);
            "create_outcome_unknown"
        } else {
            assert_failed(
                "initial pending apply",
                &scenario.apply_with_modes("pending", "resumed"),
            );
            "create_in_flight"
        };
        assert_eq!(only_current(&scenario.state_json())["kind"], current_kind);
        scenario.write_config("removed { from = mock.test.resource 'retired' }");

        let provider_before = fs::read(&scenario.mock_state).ok();
        let (output, plan, _) = scenario.save_plan(refresh, "removed.plan");
        assert_success("save removal-only plan", &output);
        assert!(matches!(
            plan.plan.effects(),
            [Effect::Remove { id }] if id.provider_instance.as_deref() == Some("east")
        ));
        assert!(
            plan.current_states.is_empty(),
            "removed rows must stay outside saved refresh snapshots"
        );

        let operation_log = scenario.project.join("removal-operations.log");
        let apply = scenario
            .carina(&["apply", "removed.plan", "--auto-approve"])
            .env("CARINA_MOCK_OP_LOG", &operation_log)
            .output()
            .expect("apply saved removal-only plan");
        assert_success("apply saved removal-only plan", &apply);
        assert!(
            scenario.state_json()["resources"]
                .as_array()
                .expect("state resources must be an array")
                .is_empty()
        );
        assert_eq!(fs::read(&scenario.mock_state).ok(), provider_before);
        assert_eq!(
            fs::read_to_string(operation_log).unwrap_or_default(),
            "",
            "state-only removal must not call the provider"
        );
    }
}

#[test]
fn saved_plan_removes_create_outcome_unknown_row() {
    exercise_saved_plan_removal_of_create(true);
}

#[test]
fn saved_plan_removes_create_in_flight_row() {
    exercise_saved_plan_removal_of_create(false);
}

fn exercise_in_flight_cutover(resource: &str) {
    let scenario = Scenario::new(resource);
    scenario.init();

    let first = scenario.apply_with_modes("pending", "resumed");
    assert_failed("initial pending apply", &first);
    let first_state = scenario.state_json();
    let first_current = only_current(&first_state);
    assert_eq!(first_current["kind"], "create_in_flight");
    assert_eq!(first_current["envelope"]["token"], "builtin-mock-pending");
    let first_started_at = first_current["started_at"].clone();
    let first_envelope = first_current["envelope"].clone();

    for (refresh, file) in [(true, "live-plan.json"), (false, "cached-plan.json")] {
        let (output, plan, raw) = scenario.save_plan(refresh, file);
        assert_success("resume plan", &output);
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            rendered.contains("resume create") && rendered.contains("(in flight since "),
            "resume plan must identify the in-flight operation and its start time:\n{rendered}"
        );
        assert_resume_only(&plan);
        assert!(
            !raw.contains("builtin-mock-pending"),
            "saved plan leaked its state-owned provider token: {raw}"
        );
        assert!(
            raw.contains("create_in_flight"),
            "saved plan must retain the address-level in-flight marker: {raw}"
        );
    }

    let second = scenario.apply_with_modes("success", "pending");
    assert_failed("second over-budget apply", &second);
    let second_state = scenario.state_json();
    let second_current = only_current(&second_state);
    assert_eq!(second_current["kind"], "create_in_flight");
    assert_eq!(second_current["started_at"], first_started_at);
    assert_eq!(
        second_current["envelope"]["token"],
        "builtin-mock-repending"
    );
    let mut expected_envelope = first_envelope;
    expected_envelope["token"] = Value::String("builtin-mock-repending".to_string());
    assert_eq!(
        second_current["envelope"], expected_envelope,
        "a re-pend may replace only the token in the persisted envelope"
    );

    let final_apply = scenario.apply_with_modes("success", "resumed");
    assert_success("resumed apply", &final_apply);
    let final_state = scenario.state_json();
    let final_current = only_current(&final_state);
    assert_eq!(final_current["kind"], "applied");
    let identifier = final_current["identifier"]
        .as_str()
        .expect("resumed identifier");
    assert!(scenario.mock_state_json()["states"][identifier].is_object());
}

#[test]
fn bound_create_in_flight_resumes_without_duplicate_create() {
    exercise_in_flight_cutover(
        r#"let pending = mock.test.resource {
  name = "bound-pending"
}"#,
    );
}

#[test]
fn anonymous_create_in_flight_resumes_without_duplicate_create() {
    exercise_in_flight_cutover(
        r#"mock.test.resource {
  name = "anonymous-pending"
}"#,
    );
}

#[test]
fn state_commands_report_create_in_flight_instead_of_empty_current_state() {
    let scenario = Scenario::new(
        r#"let pending = mock.test.resource {
  name = "state-command-pending"
}"#,
    );
    scenario.init();
    assert_failed(
        "initial pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );
    let state = scenario.state_json();
    let started_at = only_current(&state)["started_at"]
        .as_str()
        .expect("in-flight timestamp must be a string");
    let status = format!("create in flight since {started_at}");

    let list = scenario
        .carina(&["state", "list", "."])
        .output()
        .expect("run state list");
    assert_success("state list", &list);
    assert!(combined_output(&list).contains(&status));

    let lookup = scenario
        .carina(&["state", "lookup", "pending", "."])
        .output()
        .expect("run state lookup");
    assert_success("state lookup resource", &lookup);
    assert!(combined_output(&lookup).contains(&status));

    let attribute_lookup = scenario
        .carina(&["state", "lookup", "pending.name", "."])
        .output()
        .expect("run state lookup attribute");
    assert_failed("state lookup in-flight attribute", &attribute_lookup);
    let attribute_error = combined_output(&attribute_lookup);
    assert!(attribute_error.contains(&status));
    assert!(!attribute_error.contains("Attribute not found"));

    let show = scenario
        .carina(&["state", "show", "."])
        .output()
        .expect("run state show");
    assert_success("state show", &show);
    assert!(combined_output(&show).contains(&status));

    let refresh = scenario
        .carina(&["state", "refresh", "--lock=false", "."])
        .output()
        .expect("run state refresh");
    assert_success("state refresh", &refresh);
    assert!(combined_output(&refresh).contains(&status));
}

#[test]
fn wasm_bound_anonymous_moved_and_deposed_rows_resume_without_duplicate_create() {
    let wasm_path = wasm_mock_path()
        .expect("build carina-provider-mock for wasm32-wasip2 before running CLI recovery tests");
    let provider_block = format!(
        "provider mock {{\n  source = \"file://{}\"\n}}",
        wasm_path.display()
    );
    let scenario = Scenario::new_with_provider(
        r#"let old = mock.test.short_budget {
  create_mode = "resumed"
}

mock.test.short_budget {
  create_mode = "resumed"
}"#,
        provider_block,
    );
    scenario.init_accepting_egress(&wasm_path);

    let first = scenario.apply_with_modes("success", "resumed");
    assert_failed("WASM initial pending apply", &first);
    let mut first_state = scenario.state_json();
    let rows = first_state["resources"]
        .as_array_mut()
        .expect("WASM state resources must be an array");
    assert_eq!(rows.len(), 2, "bound and anonymous rows must both persist");
    assert!(
        rows.iter()
            .all(|row| row["current"]["kind"] == "create_in_flight")
    );
    let bound = rows
        .iter_mut()
        .find(|row| row["identity"] == "old")
        .expect("bound in-flight row must retain its authored identity");
    bound["deposed"] = serde_json::json!([{
        "key": "00000000-0000-4000-8000-000000000001",
        "identifier": "old-cloud-id",
        "attributes": {},
        "dependency_bindings": [],
    }]);
    scenario.write_state_json(&first_state);

    scenario.write_config(
        r#"moved {
  from = mock.test.short_budget 'old'
  to   = mock.test.short_budget 'new'
}

let new = mock.test.short_budget {
  create_mode = "resumed"
}

mock.test.short_budget {
  create_mode = "resumed"
}"#,
    );

    for (refresh, file) in [
        (true, "wasm-live-plan.json"),
        (false, "wasm-cached-plan.json"),
    ] {
        let (output, plan, raw) = scenario.save_plan(refresh, file);
        assert_success("WASM resume plan", &output);
        assert_resume_count(&plan, 2);
        assert!(
            plan.plan
                .effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Move(_))),
            "WASM plan must retain the in-flight move"
        );
        assert!(
            plan.plan.effects().iter().any(|effect| matches!(
                effect,
                Effect::Delete {
                    generation: carina_core::effect::EffectGeneration::Deposed(_key),
                    ..
                }
            )),
            "WASM plan must retain the deposed delete behind resume"
        );
        assert!(
            !raw.contains("remaining"),
            "saved plan leaked the WASM provider continuation token: {raw}"
        );
    }

    let resumed = scenario.apply_with_modes("success", "resumed");
    assert_success("WASM resumed apply", &resumed);
    let final_state = scenario.state_json();
    let rows = final_state["resources"]
        .as_array()
        .expect("final WASM state resources must be an array");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["current"]["kind"] == "applied"));
    assert!(rows.iter().any(|row| row["identity"] == "new"));
    assert!(rows.iter().all(|row| row["identity"] != "old"));
    let moved = rows
        .iter()
        .find(|row| row["identity"] == "new")
        .expect("moved row must be written at its destination");
    assert!(moved["deposed"].as_array().is_none_or(Vec::is_empty));
}

#[test]
fn moved_create_in_flight_rebinds_and_survives_another_pending_result() {
    let scenario = Scenario::new(
        r#"let old = mock.test.resource {
  name = "moved-pending"
}"#,
    );
    scenario.init();
    assert_failed(
        "initial pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );
    let first_state = scenario.state_json();
    let first_started_at = only_current(&first_state)["started_at"].clone();

    scenario.write_config(
        r#"moved {
  from = mock.test.resource 'old'
  to   = mock.test.resource 'new'
}

let new = mock.test.resource {
  name = "moved-pending"
}"#,
    );
    let (plan_output, plan, _raw) = scenario.save_plan(false, "moved-plan.json");
    assert_success("moved resume plan", &plan_output);
    assert_resume_only(&plan);
    assert!(
        plan.plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Move(_))),
        "moved in-flight plan must retain its explicit state move"
    );

    assert_failed(
        "moved re-pending apply",
        &scenario.apply_with_modes("success", "pending"),
    );
    let moved_state = scenario.state_json();
    let moved_row = only_resource(&moved_state);
    assert_eq!(moved_row["identity"], "new");
    assert_eq!(moved_row["current"]["kind"], "create_in_flight");
    assert_eq!(moved_row["current"]["started_at"], first_started_at);

    assert_success(
        "moved resumed apply",
        &scenario.apply_with_modes("success", "resumed"),
    );
    let final_state = scenario.state_json();
    let final_row = only_resource(&final_state);
    assert_eq!(final_row["identity"], "new");
    assert_eq!(final_row["current"]["kind"], "applied");
}

#[test]
fn moved_replacement_keeps_deposed_generation_until_resume_completes() {
    let scenario = Scenario::new(
        r#"let old = mock.test.resource {
  name = "before-moved-replacement"
  directives { create_before_destroy = true }
}"#,
    );
    scenario.init();
    assert_success(
        "initial successful apply",
        &scenario.apply_with_modes("success", "resumed"),
    );

    scenario.write_config(
        r#"let old = mock.test.resource {
  name = "after-moved-replacement"
  directives { create_before_destroy = true }
}"#,
    );
    assert_failed(
        "replacement pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );
    let pending_state = scenario.state_json();
    let pending_row = only_resource(&pending_state);
    assert_eq!(pending_row["current"]["kind"], "create_in_flight");
    assert_eq!(
        pending_row["deposed"]
            .as_array()
            .expect("replacement must retain its old generation")
            .len(),
        1
    );

    scenario.write_config(
        r#"moved {
  from = mock.test.resource 'old'
  to   = mock.test.resource 'new'
}

let new = mock.test.resource {
  name = "after-moved-replacement"
  directives { create_before_destroy = true }
}"#,
    );
    let delete_log = scenario.project.join("moved-replacement-delete.log");
    let moved_apply = scenario
        .carina(&["apply", ".", "--auto-approve", "--lock=false"])
        .env("CARINA_MOCK_CREATE_MODE", "success")
        .env("CARINA_MOCK_RESUME_MODE", "pending")
        .env("CARINA_MOCK_DELETE_LOG", &delete_log)
        .output()
        .expect("run moved replacement apply");
    assert_failed("moved replacement re-pending apply", &moved_apply);
    assert!(
        fs::read_to_string(&delete_log)
            .unwrap_or_default()
            .is_empty(),
        "the deposed delete must not reach the provider before the post-move resume completes"
    );

    let moved_state = scenario.state_json();
    assert_eq!(
        moved_state["resources"]
            .as_array()
            .expect("moved state resources must be an array")
            .len(),
        1,
        "the moved row must be re-keyed instead of duplicated: {moved_state:#}"
    );
    let moved_row = only_resource(&moved_state);
    assert_eq!(moved_row["identity"], "new");
    assert_eq!(moved_row["current"]["kind"], "create_in_flight");
    assert_eq!(
        moved_row["deposed"]
            .as_array()
            .expect("failed moved resume must retain the old generation")
            .len(),
        1,
        "the deposed delete must wait for the post-move ResumeCreate"
    );
}

fn moved_pending_replacement_fixture() -> Scenario {
    let scenario = Scenario::new(
        r#"let old = mock.test.resource {
  name = "before-moved-history"
  directives { create_before_destroy = true }
}"#,
    );
    scenario.init();
    assert_success(
        "initial successful apply",
        &scenario.apply_with_modes("success", "resumed"),
    );

    scenario.write_config(
        r#"let old = mock.test.resource {
  name = "after-moved-history"
  directives { create_before_destroy = true }
}"#,
    );
    assert_failed(
        "replacement pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );

    let mut state = scenario.state_json();
    let deposed = state["resources"][0]["deposed"]
        .as_array_mut()
        .expect("replacement must retain its old generation");
    assert_eq!(deposed.len(), 1);
    // The builtin mock uses one provider identifier for every create. Give
    // the old generation its own cloud identity so a failed Delete cannot be
    // mistaken for the newly completed current instance during writeback.
    deposed[0]["identifier"] = Value::String("old-cloud-id".to_string());
    scenario.write_state_json(&state);

    scenario.write_config(
        r#"moved {
  from = mock.test.resource 'old'
  to   = mock.test.resource 'new'
}

let new = mock.test.resource {
  name = "after-moved-history"
  directives { create_before_destroy = true }
}"#,
    );
    scenario
}

fn assert_moved_deposed_generation_is_retained(scenario: &Scenario) {
    let state = scenario.state_json();
    let rows = state["resources"]
        .as_array()
        .expect("moved state resources must be an array");
    assert_eq!(
        rows.len(),
        1,
        "the move must leave one destination row: {state:#}"
    );
    let row = only_resource(&state);
    assert_eq!(row["identity"], "new");
    let deposed = row["deposed"]
        .as_array()
        .expect("the destination row must retain the old generation");
    assert_eq!(deposed.len(), 1, "state lost moved history: {state:#}");
    assert_eq!(deposed[0]["identifier"], "old-cloud-id");
}

#[test]
fn moved_create_ended_keeps_deposed_generation_when_delete_is_blocked() {
    let scenario = moved_pending_replacement_fixture();
    let output = scenario.apply_with_modes("success", "no_resource");
    assert_failed("moved no-resource resume", &output);

    let rendered = combined_output(&output);
    assert!(
        !rendered.contains("CARINA_MOCK_DELETE_FAIL_FOR"),
        "the deposed Delete must remain blocked when ResumeCreate ends"
    );
    assert_moved_deposed_generation_is_retained(&scenario);
    assert_eq!(only_current(&scenario.state_json())["kind"], "none");
}

#[test]
fn moved_observed_resume_results_keep_deposed_generation_until_delete_succeeds() {
    for (resume_mode, label, delete_runs) in [
        (
            "identifier_reported_read_failed",
            "identifier_reported",
            false,
        ),
        ("resumed", "resumed", true),
    ] {
        let scenario = moved_pending_replacement_fixture();
        let output = scenario
            .carina(&["apply", ".", "--auto-approve", "--lock=false"])
            .env("CARINA_MOCK_CREATE_MODE", "success")
            .env("CARINA_MOCK_RESUME_MODE", resume_mode)
            .env("CARINA_MOCK_DELETE_FAIL_FOR", "*")
            .env("CARINA_MOCK_DELETE_FAIL_IDENTIFIER", "old-cloud-id")
            .output()
            .expect("run moved observed-result apply");
        assert_failed(&format!("moved {label} resume"), &output);

        let rendered = combined_output(&output);
        assert_eq!(
            rendered.contains("CARINA_MOCK_DELETE_FAIL_FOR"),
            delete_runs,
            "unexpected deposed Delete scheduling for {label}:\n{rendered}"
        );
        assert_moved_deposed_generation_is_retained(&scenario);
        assert_eq!(only_current(&scenario.state_json())["kind"], "applied");
    }
}

#[test]
fn moved_present_row_keeps_deposed_generation_when_delete_fails() {
    let scenario = Scenario::new(
        r#"let old = mock.test.resource {
  name = "moved-present"
}"#,
    );
    scenario.init();
    assert_success(
        "initial successful apply",
        &scenario.apply_with_modes("success", "resumed"),
    );

    let mut state = scenario.state_json();
    state["resources"][0]["deposed"] = serde_json::json!([{
        "key": "00000000-0000-4000-8000-000000000002",
        "identifier": "old-cloud-id",
        "attributes": {},
        "dependency_bindings": [],
    }]);
    scenario.write_state_json(&state);
    scenario.write_config(
        r#"moved {
  from = mock.test.resource 'old'
  to   = mock.test.resource 'new'
}

let new = mock.test.resource {
  name = "moved-present"
}"#,
    );

    let output = scenario
        .carina(&["apply", ".", "--auto-approve", "--lock=false"])
        .env("CARINA_MOCK_CREATE_MODE", "success")
        .env("CARINA_MOCK_RESUME_MODE", "resumed")
        .env("CARINA_MOCK_DELETE_FAIL_FOR", "*")
        .env("CARINA_MOCK_DELETE_FAIL_IDENTIFIER", "old-cloud-id")
        .output()
        .expect("run moved present-row apply");
    assert_failed("moved present-row apply", &output);
    assert!(combined_output(&output).contains("CARINA_MOCK_DELETE_FAIL_FOR"));
    assert_moved_deposed_generation_is_retained(&scenario);
    assert_eq!(only_current(&scenario.state_json())["kind"], "applied");
}

#[test]
fn saved_applied_move_rejects_cross_instance_plan_without_writing_state() {
    fn change_destination(value: &mut Value) -> usize {
        match value {
            Value::Object(fields) => {
                let mut changed = 0;
                if fields.get("identity").and_then(Value::as_str) == Some("new")
                    && fields.get("provider").and_then(Value::as_str) == Some("mock")
                    && fields.get("resource_type").and_then(Value::as_str) == Some("test.resource")
                {
                    assert_eq!(fields["provider_instance"], "east");
                    fields.insert("provider_instance".into(), Value::from("west"));
                    changed += 1;
                }
                if fields.get("id").is_some_and(|id| id["identity"] == "new")
                    && let Some(Value::Object(directives)) = fields.get_mut("directives")
                {
                    directives.insert("provider_instance".into(), Value::from("west"));
                }
                changed + fields.values_mut().map(change_destination).sum::<usize>()
            }
            Value::Array(values) => values.iter_mut().map(change_destination).sum(),
            _ => 0,
        }
    }

    let scenario = saved_applied_move_fixture();
    let state_before = fs::read(scenario.project.join("carina.state.json")).unwrap();
    let mock_before = fs::read(&scenario.mock_state).unwrap();
    let mut plan: Value =
        serde_json::from_slice(&fs::read(scenario.project.join("applied-move.plan")).unwrap())
            .unwrap();
    assert!(
        change_destination(&mut plan) >= 3,
        "fixture must change all destination IDs"
    );
    for field in ["sorted_resources", "current_states"] {
        assert!(
            plan[field].as_array().unwrap().iter().any(|record| {
                record["id"]["identity"] == "new" && record["id"]["provider_instance"] == "west"
            }),
            "{field} must contain the tampered destination"
        );
    }
    assert!(
        plan["plan"]["effects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|effect| {
                effect["Move"]["to"]["provider_instance"] == "west"
                    && effect["Move"]["from"]["provider_instance"] == "east"
            })
    );
    fs::write(
        scenario.project.join("cross-instance.plan"),
        serde_json::to_vec_pretty(&plan).unwrap(),
    )
    .unwrap();

    let output = scenario
        .carina(&["apply", "cross-instance.plan", "--auto-approve"])
        .output()
        .expect("apply tampered move plan");
    assert_failed("cross-instance saved move", &output);
    let rendered = combined_output(&output);
    assert!(rendered.contains(
        "move mock.test.resource.old (provider instance east) -> mock.test.resource.new (provider instance west) crosses provider instances"
    ), "{rendered}");
    assert_eq!(
        fs::read(scenario.project.join("carina.state.json")).unwrap(),
        state_before
    );
    assert_eq!(fs::read(&scenario.mock_state).unwrap(), mock_before);
}

#[test]
fn saved_applied_move_applies_with_the_same_provider_instance() {
    let scenario = saved_applied_move_fixture();
    let mock_before = fs::read(&scenario.mock_state).unwrap();
    let output = scenario
        .carina(&["apply", "applied-move.plan", "--auto-approve"])
        .output()
        .expect("apply unedited move plan");
    assert_success("same-instance saved move", &output);
    let state = scenario.state_json();
    let row = only_resource(&state);
    assert_eq!(row["identity"], "new");
    assert_eq!(row["directives"]["provider_instance"], "east");
    assert_eq!(row["current"]["kind"], "applied");
    assert_eq!(fs::read(&scenario.mock_state).unwrap(), mock_before);
}

fn saved_applied_move_fixture() -> Scenario {
    let scenario = Scenario::new_with_provider("", String::new());
    fs::write(
        scenario.project.join("providers.crn"),
        r#"provider mock {}
let east = provider mock {}
let west = provider mock {}
"#,
    )
    .unwrap();
    let resource = |identity| {
        format!(
            r#"let {identity} = mock.test.resource {{
  name = "moved-applied"
  directives {{ provider = east }}
}}
"#
        )
    };
    fs::write(scenario.project.join("resources.crn"), resource("old")).unwrap();
    scenario.init();
    assert_success(
        "initial applied row",
        &scenario.apply_with_modes("success", "resumed"),
    );
    assert_eq!(only_current(&scenario.state_json())["kind"], "applied");
    fs::write(scenario.project.join("resources.crn"), resource("new")).unwrap();
    fs::write(
        scenario.project.join("moves.crn"),
        r#"moved {
  from = mock.test.resource 'old'
  to = mock.test.resource 'new'
}
"#,
    )
    .unwrap();
    let (output, plan, _) = scenario.save_plan(false, "applied-move.plan");
    assert_success("plan applied move", &output);
    assert!(matches!(plan.plan.effects(),
        [Effect::Move(edge)] if edge.from().provider_instance() == Some("east")
            && edge.to().provider_instance() == Some("east")
    ));
    scenario
}

#[test]
fn moved_create_in_flight_rejects_a_changed_provider_instance() {
    let scenario = Scenario::new_with_provider(
        r#"let old = mock.test.resource {
  name = "moved-route"
  directives { provider = east }
}"#,
        r#"provider mock {}

let east = provider mock {}
let west = provider mock {}"#
            .to_string(),
    );
    scenario.init();
    assert_failed(
        "initial pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );
    assert_eq!(
        only_resource(&scenario.state_json())["directives"]["provider_instance"],
        "east"
    );

    scenario.write_config(
        r#"moved {
  from = mock.test.resource 'old'
  to   = mock.test.resource 'new'
}

let new = mock.test.resource {
  name = "moved-route"
  directives { provider = west }
}"#,
    );
    let output = scenario
        .carina(&["plan", "--refresh=false", "."])
        .output()
        .expect("run moved provider-routing plan");
    assert_failed("moved provider-routing plan", &output);
    let rendered = combined_output(&output);
    assert!(
        rendered.contains("cannot move a resource between provider instances")
            && rendered.contains("mock.test.resource.old")
            && rendered.contains("mock.test.resource.new")
            && rendered.contains("east")
            && rendered.contains("west")
            && rendered.contains("`removed` plus `import`"),
        "plan must reject the moved block before planning a resume:\n{rendered}"
    );
    assert!(
        !rendered.contains("resume create"),
        "a routing mismatch must not plan ResumeCreate:\n{rendered}"
    );
}

#[test]
fn replacement_create_in_flight_keeps_deposed_generation_until_resume() {
    let scenario = Scenario::new(
        r#"let pending = mock.test.resource {
  name = "before-replacement"
  directives { create_before_destroy = true }
}"#,
    );
    scenario.init();
    assert_success(
        "initial successful apply",
        &scenario.apply_with_modes("success", "resumed"),
    );

    scenario.write_config(
        r#"let pending = mock.test.resource {
  name = "after-replacement"
  directives { create_before_destroy = true }
}"#,
    );
    assert_failed(
        "replacement pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );
    let pending_state = scenario.state_json();
    let pending_row = only_resource(&pending_state);
    assert_eq!(pending_row["current"]["kind"], "create_in_flight");
    assert_eq!(
        pending_row["deposed"]
            .as_array()
            .expect("replacement row must carry deposed generations")
            .len(),
        1
    );

    let (plan_output, plan, _raw) = scenario.save_plan(false, "replacement-plan.json");
    assert_success("replacement resume plan", &plan_output);
    assert_resume_only(&plan);
    assert!(
        plan.plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Delete {
                id: _id,
                identifier: _identifier,
                generation: carina_core::effect::EffectGeneration::Deposed(_key),
                directives: _directives,
                binding: _binding,
                dependencies: _dependencies,
                explicit_dependencies: _explicit_dependencies,
                blocked_by_updates: _blocked_by_updates,
            }
        )),
        "the old generation must remain scheduled for deletion"
    );

    assert_success(
        "replacement resumed apply",
        &scenario.apply_with_modes("success", "resumed"),
    );
    let final_state = scenario.state_json();
    let final_row = only_resource(&final_state);
    assert_eq!(final_row["current"]["kind"], "applied");
    assert!(
        final_row["deposed"].as_array().is_none_or(Vec::is_empty),
        "the deposed generation may leave state only after its delete succeeds"
    );
}

#[test]
fn no_resource_resume_clears_only_current_and_keeps_deposed_generation() {
    let scenario = Scenario::new(
        r#"let pending = mock.test.resource {
  name = "before-discard"
  directives { create_before_destroy = true }
}"#,
    );
    scenario.init();
    assert_success(
        "initial successful apply",
        &scenario.apply_with_modes("success", "resumed"),
    );
    scenario.write_config(
        r#"let pending = mock.test.resource {
  name = "after-discard"
  directives { create_before_destroy = true }
}"#,
    );
    assert_failed(
        "replacement pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );

    let no_resource = scenario.apply_with_modes("success", "no_resource");
    assert_failed("no_resource resume apply", &no_resource);
    let state = scenario.state_json();
    let row = only_resource(&state);
    assert_eq!(row["current"]["kind"], "none");
    assert_eq!(
        row["deposed"]
            .as_array()
            .expect("no_resource replacement must retain its old generation")
            .len(),
        1,
        "only the provider-ended current slot may be cleared"
    );

    let plan_output = scenario
        .carina(&[
            "plan",
            "--refresh=false",
            "--out",
            "no_resource-next-plan.json",
            ".",
        ])
        .output()
        .expect("run plan after no_resource resume");
    assert_success("plan after no_resource resume", &plan_output);
    let plan: PlanFile = serde_json::from_str(
        &fs::read_to_string(scenario.project.join("no_resource-next-plan.json"))
            .expect("read plan after no_resource resume"),
    )
    .expect("decode plan after no_resource resume");
    assert_eq!(
        plan.plan
            .effects()
            .iter()
            .filter(|effect| matches!(effect, Effect::Create(_resource)))
            .count(),
        1,
        "the absent current instance must be recreated"
    );
    assert_eq!(
        plan.plan
            .effects()
            .iter()
            .filter(|effect| matches!(
                effect,
                Effect::Delete {
                    generation: carina_core::effect::EffectGeneration::Deposed(_key),
                    ..
                }
            ))
            .count(),
        1,
        "the retained deposed generation must still be deleted"
    );
}

#[test]
fn issued_not_created_resume_stays_in_flight() {
    let scenario = Scenario::new(
        r#"let pending = mock.test.resource {
  name = "issued-not_created"
}"#,
    );
    scenario.init();
    assert_failed(
        "initial pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );

    // Model a create that learned its identifier while it was pending. The
    // persisted identifier selects the issued resume witness on the next run.
    let mut state = scenario.state_json();
    state["resources"][0]["current"]["envelope"]["identifier"] =
        Value::String("mock-id".to_string());
    scenario.write_state_json(&state);

    let resumed = scenario.apply_with_modes("success", "not_created");
    assert_failed("issued not_created resume", &resumed);
    let state = scenario.state_json();
    let current = only_current(&state);
    assert_eq!(current["kind"], "create_in_flight");
    assert_eq!(current["envelope"]["identifier"], "mock-id");

    let (output, plan, _raw) = scenario.save_plan(false, "issued-not_created-next.json");
    assert_success("plan after issued not_created resume", &output);
    assert_resume_only(&plan);

    assert_success(
        "complete issued resume",
        &scenario.apply_with_modes("success", "resumed"),
    );
    let state = scenario.state_json();
    assert_eq!(only_current(&state)["identifier"], "mock-id");
    assert!(scenario.mock_state_json()["states"]["mock-id"].is_object());
    let (output, plan, _) = scenario.save_plan(true, "issued-resume-converged.json");
    assert_success("plan after completed issued resume", &output);
    assert!(plan.plan.effects().is_empty());
}

#[test]
fn identifier_reported_read_failed_resume_marks_unknowns_without_replacing_or_regenerating_prefix()
{
    let scenario = Scenario::new(
        r#"let pending = mock.test.resource {
  name_prefix = "resume-read-failed-"
}"#,
    );
    scenario.init();
    assert_failed(
        "initial pending apply",
        &scenario.apply_with_modes("pending", "resumed"),
    );

    let resumed = scenario.apply_with_modes("success", "identifier_reported_read_failed");
    assert_failed("identifier-reported with failed read resume", &resumed);
    let state = scenario.state_json();
    let current = only_current(&state);
    assert_eq!(current["kind"], "applied");
    let identifier = current["identifier"].as_str().expect("resumed identifier");
    assert!(scenario.mock_state_json()["states"][identifier].is_object());
    assert!(
        current["partial_read"]["missing_attributes"]
            .as_array()
            .is_some_and(|attributes| attributes.iter().any(|attr| attr == "name")),
        "the failed observation must persist a marker for the missing generated name: {current:#}"
    );

    let cached_output = scenario
        .carina(&[
            "plan",
            "--refresh=false",
            "--out",
            "read-failed-cached-plan.json",
            ".",
        ])
        .output()
        .expect("run cached plan after failed post-create read");
    assert_success("cached plan after failed post-create read", &cached_output);
    let cached_plan: PlanFile = serde_json::from_str(
        &fs::read_to_string(scenario.project.join("read-failed-cached-plan.json"))
            .expect("read cached plan"),
    )
    .expect("decode cached plan");
    assert!(
        !cached_plan.plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Create(_)
                | Effect::Delete {
                    generation: carina_core::effect::EffectGeneration::Current,
                    ..
                }
        )),
        "a cached plan must not replace a resource whose post-create values are unknown: {:#?}",
        cached_plan.plan.effects()
    );
    assert!(matches!(
        cached_plan.sorted_resources[0].attributes.get("name"),
        Some(carina_core::resource::Value::Deferred(
            carina_core::resource::DeferredValue::Unknown(
                carina_core::resource::ApplyTimeUnknown::PendingReRead(_)
            )
        ))
    ));

    // Make the next provider observation impossible to confuse with a newly
    // generated fallback. The exact observed value must replace the stale
    // pending re-read unknown in the refreshed desired resource.
    let provider_returned_name = "provider-returned-exact-name";
    let mut provider_state = scenario.mock_state_json();
    provider_state["states"][&mock_state::identifier(&scenario.project, "pending")]["name"] =
        Value::String(provider_returned_name.to_string());
    scenario.write_mock_state_json(&provider_state);

    let read_outcome = scenario.project.join("read-outcome.txt");
    let live_output = scenario
        .carina(&["plan", "--out", "read-failed-live-plan.json", "."])
        .env("CARINA_MOCK_READ_OUTCOME_PATH", &read_outcome)
        .env("CARINA_MOCK_READ_DELAY_MS_FOR", "test.resource.pending")
        .env("CARINA_MOCK_READ_DELAY_MS", "1")
        .output()
        .expect("run refresh-enabled plan after failed post-create read");
    assert_success(
        "refresh-enabled plan after failed post-create read",
        &live_output,
    );
    assert_eq!(
        fs::read_to_string(read_outcome).expect("refresh must report its read outcome"),
        "completed\n",
        "the next refresh-enabled plan must retry the provider read"
    );
    let live_plan: PlanFile = serde_json::from_str(
        &fs::read_to_string(scenario.project.join("read-failed-live-plan.json"))
            .expect("read refresh-enabled plan"),
    )
    .expect("decode refresh-enabled plan");
    assert!(
        !live_plan.plan.effects().iter().any(|effect| matches!(
            effect,
            Effect::Create(_)
                | Effect::Delete {
                    generation: carina_core::effect::EffectGeneration::Current,
                    ..
                }
        )),
        "the refreshed resource must not be replaced: {:#?}",
        live_plan.plan.effects()
    );
    let refreshed_name = live_plan.sorted_resources[0]
        .attributes
        .get("name")
        .expect("the refreshed desired resource keeps its generated name");
    assert!(
        matches!(
            refreshed_name,
            carina_core::resource::Value::Concrete(
                carina_core::resource::ConcreteValue::String(name)
            ) if name.expose_plaintext() == provider_returned_name
        ),
        "a successful refresh must use the exact provider-returned name {provider_returned_name:?}, got {refreshed_name:?}"
    );
}

fn applied_prefixed_name(scenario: &Scenario) -> String {
    let state = scenario.state_json();
    only_current(&state)["attributes"]["name"]
        .as_str()
        .expect("applied prefix fixture stores its generated name")
        .to_string()
}

fn assert_plan_keeps_prefixed_name(plan: &PlanFile, expected: &str) {
    assert!(
        matches!(
            plan.sorted_resources[0].attributes.get("name"),
            Some(carina_core::resource::Value::Concrete(
                carina_core::resource::ConcreteValue::String(name)
            )) if name.expose_plaintext() == expected
        ),
        "refreshed desired name must stay equal to the persisted generated name {expected:?}, got {:?}",
        plan.sorted_resources[0].attributes.get("name")
    );
}

#[test]
fn absent_refresh_recreates_with_the_stored_prefixed_name() {
    let scenario = Scenario::new(
        r#"let prefixed = mock.test.resource {
  name_prefix = "absent-refresh-"
}"#,
    );
    scenario.init();
    let apply = scenario.apply_with_modes("success", "resumed");
    assert_success("initial prefixed apply", &apply);
    let stored_name = applied_prefixed_name(&scenario);

    let mut provider_state = scenario.mock_state_json();
    provider_state["states"] = serde_json::json!({});
    scenario.write_mock_state_json(&provider_state);

    let (output, plan, _raw) = scenario.save_plan(true, "absent-prefix-plan.json");
    assert_success("plan after out-of-band deletion", &output);
    assert_plan_keeps_prefixed_name(&plan, &stored_name);
    assert!(
        plan.plan
            .effects()
            .iter()
            .any(|effect| matches!(effect, Effect::Create(_))),
        "the absent resource must be recreated: {:#?}",
        plan.plan.effects()
    );
}

#[test]
fn refresh_omitting_prefixed_name_keeps_stored_desired_name() {
    let scenario = Scenario::new(
        r#"let prefixed = mock.test.resource {
  name_prefix = "omitted-refresh-"
}"#,
    );
    scenario.init();
    let apply = scenario.apply_with_modes("success", "resumed");
    assert_success("initial prefixed apply", &apply);
    let stored_name = applied_prefixed_name(&scenario);

    let mut provider_state = scenario.mock_state_json();
    provider_state["states"][&mock_state::identifier(&scenario.project, "prefixed")]
        .as_object_mut()
        .expect("mock resource attributes are an object")
        .remove("name");
    scenario.write_mock_state_json(&provider_state);

    let (output, plan, _raw) = scenario.save_plan(true, "omitted-prefix-plan.json");
    assert_success("plan after provider omitted prefixed name", &output);
    assert_plan_keeps_prefixed_name(&plan, &stored_name);
}
