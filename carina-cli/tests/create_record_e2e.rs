//! State on disk while each #4814 case-table create is unanswered.
#![cfg(unix)]

use std::fs;
use std::io::ErrorKind;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const APP: &str = "test.resource.app";
const KID: &str = "test.resource.kids.a";
const PRODUCER: &str = "test.deferred_source.producer";

struct Project {
    _temp: TempDir,
    root: PathBuf,
    mock_state: PathBuf,
    generated_strings: &'static str,
    default_lock: bool,
}

impl Project {
    fn new(source: &str) -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let root = temp.path().to_path_buf();
        fs::write(root.join("providers.crn"), "provider mock {}\n").expect("write providers.crn");
        fs::write(
            root.join("backend.crn"),
            "backend local { path = \"carina.state.json\" }\n",
        )
        .expect("write backend.crn");
        let project = Self {
            mock_state: root.join("mock-provider-state.json"),
            _temp: temp,
            root,
            generated_strings: r#"["a"]"#,
            default_lock: false,
        };
        project.write_main(source);
        assert_success("carina init", &project.run(&["init", "."]));
        project
    }

    fn write_main(&self, source: &str) {
        fs::write(self.root.join("main.crn"), source).expect("write main.crn");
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
            .current_dir(&self.root)
            .env("PWD", &self.root)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CARINA_MOCK_STATE_FILE", &self.mock_state)
            .env("CARINA_MOCK_GENERATED_STRINGS", self.generated_strings);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run carina")
    }

    fn apply_command(&self, source: &str) -> Command {
        let mut command = self.command(&["apply", source, "--auto-approve"]);
        if !self.default_lock {
            command.arg("--lock=false");
        }
        command
    }

    fn apply(&self) {
        assert_success(
            "fixture apply",
            &self.apply_command(".").output().expect("run fixture apply"),
        );
    }

    fn save_plan(&self) {
        assert_success("save plan", &self.run(&["plan", ".", "--out", "p.plan"]));
    }

    fn state_path(&self) -> PathBuf {
        self.root.join("carina.state.json")
    }

    fn state(&self) -> Value {
        match fs::read(self.state_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).expect("parse local state"),
            Err(error) if error.kind() == ErrorKind::NotFound => Value::Null,
            Err(error) => panic!("read local state: {error}"),
        }
    }

    fn applied(&self, address: &str) -> Value {
        let state = self.state();
        assert_applied(&state, address).clone()
    }

    fn leave_deposed(&self, address: &str, old: &Value) -> Value {
        let output = self
            .apply_command(".")
            .env("CARINA_MOCK_DELETE_FAIL_FOR", address)
            .output()
            .expect("run replacement with failed delete");
        let text = output_text(&output);
        assert!(!output.status.success(), "delete must fail\n{text}");
        assert!(
            text.contains("CARINA_MOCK_DELETE_FAIL_FOR") && text.contains(address),
            "fixture must fail on the selected delete\n{text}"
        );
        let current = self.applied(address);
        assert_ne!(identifier(&current), identifier(old));
        assert_deposed(&current, &[identifier(old)]);
        current
    }

    fn assert_cloud_absent(&self, identifiers: &[&str]) {
        let cloud: Value =
            serde_json::from_slice(&fs::read(&self.mock_state).expect("read mock provider state"))
                .expect("parse mock provider state");
        let states = cloud["states"].as_object().expect("mock states are a map");
        for identifier in identifiers {
            assert!(
                !states.contains_key(*identifier),
                "deleted generation {identifier} is still in the provider"
            );
        }
    }

    fn start_create(&self, source: &str, address: &str) -> PendingApply {
        let ready = self.root.join("create.ready");
        let release = self.root.join("create.release");
        let stdout = self.root.join("apply.stdout");
        let stderr = self.root.join("apply.stderr");
        let child = self
            .apply_command(source)
            .env("CARINA_MOCK_CREATE_DELAY_MS", "60000")
            .env("CARINA_MOCK_CREATE_DELAY_MS_FOR", address)
            .env("CARINA_MOCK_CREATE_READY_PATH", &ready)
            .env("CARINA_MOCK_CREATE_RELEASE_PATH", &release)
            .stdin(Stdio::null())
            .stdout(Stdio::from(fs::File::create(&stdout).expect("open stdout")))
            .stderr(Stdio::from(fs::File::create(&stderr).expect("open stderr")))
            .spawn()
            .expect("spawn carina apply");
        let mut pending = PendingApply {
            child: Some(child),
            address: address.to_owned(),
            state: Value::Null,
            release,
            stdout,
            stderr,
        };
        pending.wait_for("create readiness file", || ready.is_file());
        pending.state = self.state();
        pending
    }
}

struct PendingApply {
    child: Option<Child>,
    address: String,
    state: Value,
    release: PathBuf,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl PendingApply {
    fn output(&self) -> String {
        format!(
            "stdout:\n{}\nstderr:\n{}",
            fs::read_to_string(&self.stdout).unwrap_or_default(),
            fs::read_to_string(&self.stderr).unwrap_or_default(),
        )
    }

    fn wait_for(&mut self, label: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = self
                .child
                .as_mut()
                .expect("apply child is owned")
                .try_wait()
                .expect("poll apply child");
            assert!(
                status.is_none(),
                "apply exited {status:?} before {label} for {}\n{}",
                self.address,
                self.output()
            );
            if ready() {
                return;
            }
            // wall-clock-ok: hang guard for a real apply child's readiness/checkpoint handshake.
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {label} for {}\n{}",
                self.address,
                self.output()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_record(&self, deposed: &[&str]) -> &Value {
        let row = row(&self.state, &self.address);
        assert_eq!(
            row["current"]["kind"], "create_outcome_unknown",
            "{} must record its unanswered create\n{row:#}",
            self.address
        );
        assert!(
            row["current"]["started_at"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "the create record must include its start time\n{row:#}"
        );
        assert_deposed(row, deposed);
        row
    }

    fn wait_for_applied(&mut self, project: &Project, address: &str) {
        let mut state = Value::Null;
        self.wait_for("completed sibling checkpoint", || {
            state = project.state();
            find_row(&state, address).is_some_and(|row| row["current"]["kind"] == "applied")
        });
        self.state = state;
    }

    fn kill_and_plan(mut self, project: &Project) {
        let child = self.child.as_mut().expect("apply child is owned");
        // Child::kill sends SIGKILL on Unix.
        child.kill().expect("SIGKILL apply child");
        let status = child.wait().expect("reap killed apply child");
        self.child.take();
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{}", self.output());
        let before = row(&self.state, &self.address);
        let after_kill = project.state();
        assert_eq!(
            row(&after_kill, &self.address),
            before,
            "SIGKILL must leave the unanswered create record unchanged"
        );

        let plan = project.run(&["plan", "."]);
        let text = output_text(&plan);
        assert!(
            !plan.status.success(),
            "the unanswered create must block the next plan\n{text}"
        );
        assert!(text.contains("outcome is unknown"), "{text}");
        assert!(
            text.contains(&format!("mock.{}", self.address)),
            "the blocked plan must identify {}\n{text}",
            self.address
        );
        assert_eq!(
            row(&project.state(), &self.address),
            before,
            "the blocked plan must leave the create record unchanged"
        );
    }

    fn release(mut self, project: &Project) -> Value {
        fs::write(&self.release, "release\n").expect("release mock create");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self
                .child
                .as_mut()
                .expect("apply child is owned")
                .try_wait()
                .expect("poll released apply")
            {
                self.child.take();
                assert!(status.success(), "released apply failed\n{}", self.output());
                return project.state();
            }
            // wall-clock-ok: hang guard for a real apply child after releasing its create.
            assert!(
                Instant::now() < deadline,
                "released apply did not exit\n{}",
                self.output()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for PendingApply {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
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
        output_text(output)
    );
}

fn find_row<'a>(state: &'a Value, address: &str) -> Option<&'a Value> {
    state["resources"].as_array()?.iter().find(|row| {
        row["provider"] == "mock"
            && row["resource_type"]
                .as_str()
                .zip(row["identity"].as_str())
                .is_some_and(|(kind, identity)| format!("{kind}.{identity}") == address)
    })
}

fn row<'a>(state: &'a Value, address: &str) -> &'a Value {
    find_row(state, address).unwrap_or_else(|| {
        panic!("no state row for {address} while its create is unanswered\n{state:#}")
    })
}

fn assert_applied<'a>(state: &'a Value, address: &str) -> &'a Value {
    let row = row(state, address);
    assert_eq!(row["current"]["kind"], "applied", "{address}\n{row:#}");
    assert!(
        !identifier(row).is_empty(),
        "applied row needs an identifier"
    );
    row
}

fn identifier(row: &Value) -> &str {
    row["current"]["identifier"]
        .as_str()
        .expect("applied identifier")
}

fn name(row: &Value) -> &str {
    row["current"]["attributes"]["name"]
        .as_str()
        .expect("applied name")
}

fn assert_deposed(row: &Value, expected: &[&str]) {
    let entries = match row.get("deposed") {
        None => &[][..],
        Some(Value::Array(entries)) => entries.as_slice(),
        other => panic!("deposed must be an array when present: {other:?}"),
    };
    let mut actual: Vec<_> = entries
        .iter()
        .map(|entry| {
            entry["identifier"]
                .as_str()
                .expect("deposed provider identifier")
        })
        .collect();
    let mut expected = expected.to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "wrong deposed generations\n{row:#}");
}

fn resource(identity: &str, attributes: &str, create_first: bool) -> String {
    let directive = if create_first {
        " directives { create_before_destroy = true }"
    } else {
        ""
    };
    format!("let {identity} = mock.test.resource {{ {attributes}{directive} }}\n")
}

fn app(name: &str, create_first: bool) -> String {
    resource("app", &format!(r#"name = "{name}""#), create_first)
}

fn prefixed_app(key: &str, create_first: bool) -> String {
    resource(
        "app",
        &format!(r#"name_prefix = "app-" replacement_key = "{key}""#),
        create_first,
    )
}

fn children(producer: &str, suffix: &str, create_first: bool) -> String {
    let directive = if create_first {
        " directives { create_before_destroy = true }"
    } else {
        ""
    };
    format!(
        r#"let producer = mock.test.deferred_source {{ name = "{producer}" }}
let kids = for item in producer.generated_strings {{
  mock.test.resource {{ name = "c-${{item}}{suffix}"{directive} }}
}}
"#
    )
}

fn replacement(before: &str, after: &str, address: &str) -> (Project, Value) {
    let project = Project::new(before);
    project.apply();
    let old = project.applied(address);
    project.write_main(after);
    (project, old)
}

fn constrained_child(iterable: &str, create_first: bool) -> String {
    let directive = if create_first {
        " directives { create_before_destroy = true }"
    } else {
        ""
    };
    format!(
        "for item in {iterable} {{\n  mock.test.creation_constrained {{ name = item generation = 1{directive} }}\n}}\n"
    )
}

fn runtime_replacement(create_first: bool) -> (Project, String, Value) {
    let project = Project::new(&constrained_child(r#"["a"]"#, create_first));
    project.apply();
    let state = project.state();
    let rows = state["resources"]
        .as_array()
        .expect("initial resource rows");
    assert_eq!(rows.len(), 1, "the literal loop has one child");
    let identity = rows[0]["identity"]
        .as_str()
        .expect("anonymous child identity");
    let address = format!("test.creation_constrained.{identity}");
    let old = project.applied(&address);
    project.write_main(&format!(
        "let producer = mock.test.deferred_source {{ name = \"p1\" }}\n{}",
        constrained_child("producer.generated_strings", create_first)
    ));
    (project, address, old)
}

fn import_fixture() -> (Project, String) {
    let project = Project::new(&resource("ext", r#"name = "ext""#, false));
    project.apply();
    let identifier = identifier(&project.applied("test.resource.ext")).to_owned();
    fs::remove_file(project.state_path()).expect("forget seed state, keeping the cloud resource");
    (project, identifier)
}

fn import_with_app(identifier: &str) -> String {
    format!(
        "{}{}import {{ to = mock.test.resource \"ext\" id = \"{identifier}\" }}\n",
        resource("ext", r#"name = "ext""#, false),
        app("one", false)
    )
}

fn moved_app(create_first: bool) -> String {
    format!(
        "moved {{\n  from = mock.test.resource 'app'\n  to = mock.test.resource 'app2'\n}}\n{}",
        resource("app2", r#"name = "two""#, create_first)
    )
}

#[test]
fn p1_create_record_survives_sigkill() {
    let mut project = Project::new(&app("one", false));
    project.default_lock = true;
    let pending = project.start_create(".", APP);
    pending.assert_record(&[]);
    assert!(project.root.join("carina.state.lock").is_file());
    pending.kill_and_plan(&project);
}

#[test]
fn p1_released_create_becomes_applied() {
    let mut project = Project::new(&app("one", false));
    project.default_lock = true;
    let pending = project.start_create(".", APP);
    pending.assert_record(&[]);
    let state = pending.release(&project);
    assert_applied(&state, APP);
}

#[test]
fn p2_prefix_create_record_keeps_issued_name() {
    let project = Project::new(&resource("app", r#"name_prefix = "app-""#, false));
    let pending = project.start_create(".", APP);
    let record = pending.assert_record(&[]);
    let issued = record["current"]["issued_names"]["name"]
        .as_str()
        .expect("issued name");
    assert!(
        issued.starts_with("app-") && issued.len() > "app-".len(),
        "{record:#}"
    );
    assert_eq!(record["prefixes"]["name"], "app-");
    pending.kill_and_plan(&project);
}

#[test]
fn p3_saved_plan_create_record_survives_sigkill() {
    let project = Project::new(&app("one", false));
    project.save_plan();
    let pending = project.start_create("p.plan", APP);
    pending.assert_record(&[]);
    pending.kill_and_plan(&project);
}

#[test]
fn p4_missing_cloud_resource_is_not_deposed() {
    let project = Project::new(&app("one", false));
    project.apply();
    project.applied(APP);
    fs::remove_file(&project.mock_state).expect("remove resource out of band");
    let pending = project.start_create(".", APP);
    pending.assert_record(&[]);
    pending.kill_and_plan(&project);
}

#[test]
fn p5_completed_sibling_keeps_unanswered_create_record() {
    let project = Project::new(&format!(
        "{}{}",
        app("one", false),
        resource("other", r#"name = "other""#, false)
    ));
    let mut pending = project.start_create(".", APP);
    let first_record = pending.assert_record(&[]).clone();
    // The sibling's later checkpoint must also carry the unanswered create.
    pending.wait_for_applied(&project, "test.resource.other");
    assert_eq!(pending.assert_record(&[]), &first_record);
    assert_applied(&pending.state, "test.resource.other");
    pending.kill_and_plan(&project);
}

#[test]
fn c1_create_first_record_keeps_old_generation() {
    let (project, old) = replacement(&app("one", true), &app("two", true), APP);
    let pending = project.start_create(".", APP);
    pending.assert_record(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn c2_create_first_prefix_record_uses_new_name() {
    let (project, old) = replacement(&prefixed_app("one", true), &prefixed_app("two", true), APP);
    let pending = project.start_create(".", APP);
    let record = pending.assert_record(&[identifier(&old)]);
    let issued = record["current"]["issued_names"]["name"]
        .as_str()
        .expect("new issued name");
    assert!(issued.starts_with("app-"), "{record:#}");
    assert_ne!(issued, name(&old));
    assert_eq!(record["deposed"][0]["attributes"]["name"], name(&old));
    assert_eq!(record["prefixes"]["name"], "app-");
    pending.kill_and_plan(&project);
}

#[test]
fn c3_saved_plan_create_first_record_keeps_old_generation() {
    let (project, old) = replacement(&app("one", true), &app("two", true), APP);
    project.save_plan();
    let pending = project.start_create("p.plan", APP);
    pending.assert_record(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn c4_create_first_record_keeps_both_generations() {
    let (project, one) = replacement(&app("one", true), &app("two", true), APP);
    let two = project.leave_deposed(APP, &one);
    project.write_main(&app("three", true));
    let pending = project.start_create(".", APP);
    pending.assert_record(&[identifier(&one), identifier(&two)]);
    pending.kill_and_plan(&project);
}

#[test]
fn d1_delete_first_record_has_no_deposed_generation() {
    let (project, old) = replacement(&app("one", false), &app("two", false), APP);
    let pending = project.start_create(".", APP);
    pending.assert_record(&[]);
    project.assert_cloud_absent(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn d2_delete_first_prefix_record_reuses_old_name() {
    let (project, old) = replacement(
        &prefixed_app("one", false),
        &prefixed_app("two", false),
        APP,
    );
    let pending = project.start_create(".", APP);
    let record = pending.assert_record(&[]);
    assert_eq!(record["current"]["issued_names"]["name"], name(&old));
    assert_eq!(record["prefixes"]["name"], "app-");
    project.assert_cloud_absent(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn d3_saved_plan_delete_first_record_has_no_deposed_generation() {
    let (project, old) = replacement(&app("one", false), &app("two", false), APP);
    project.save_plan();
    let pending = project.start_create("p.plan", APP);
    pending.assert_record(&[]);
    project.assert_cloud_absent(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn d4_delete_first_record_drops_both_deleted_generations() {
    let (project, one) = replacement(&app("one", true), &app("two", true), APP);
    let two = project.leave_deposed(APP, &one);
    project.write_main(&app("three", false));
    let pending = project.start_create(".", APP);
    pending.assert_record(&[]);
    project.assert_cloud_absent(&[identifier(&one), identifier(&two)]);
    pending.kill_and_plan(&project);
}

#[test]
fn r1_deferred_child_create_record() {
    let project = Project::new(&children("p1", "", false));
    let pending = project.start_create(".", KID);
    pending.assert_record(&[]);
    assert_applied(&pending.state, PRODUCER);
    pending.kill_and_plan(&project);
}

#[test]
fn r2_deferred_create_first_record_keeps_old_generation() {
    let (project, old) = replacement(
        &children("p1", "-1", true),
        &children("p2", "-2", true),
        KID,
    );
    let pending = project.start_create(".", KID);
    pending.assert_record(&[identifier(&old)]);
    assert_applied(&pending.state, PRODUCER);
    pending.kill_and_plan(&project);
}

#[test]
fn r2_saved_plan_deferred_create_first_record_keeps_old_generation() {
    let (project, old) = replacement(
        &children("p1", "-1", true),
        &children("p2", "-2", true),
        KID,
    );
    project.save_plan();
    let pending = project.start_create("p.plan", KID);
    pending.assert_record(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn r3_deferred_delete_first_record_has_no_deposed_generation() {
    let (project, old) = replacement(
        &children("p1", "-1", false),
        &children("p2", "-2", false),
        KID,
    );
    let pending = project.start_create(".", KID);
    pending.assert_record(&[]);
    project.assert_cloud_absent(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn r3_saved_plan_deferred_delete_first_record_has_no_deposed_generation() {
    let (project, old) = replacement(
        &children("p1", "-1", false),
        &children("p2", "-2", false),
        KID,
    );
    project.save_plan();
    let pending = project.start_create("p.plan", KID);
    pending.assert_record(&[]);
    project.assert_cloud_absent(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn r3_deposed_delete_first_record_drops_both_deleted_generations() {
    let (project, one) = replacement(
        &children("p1", "-1", true),
        &children("p2", "-2", true),
        KID,
    );
    let two = project.leave_deposed(KID, &one);
    project.write_main(&children("p3", "-3", false));
    let pending = project.start_create(".", KID);
    pending.assert_record(&[]);
    project.assert_cloud_absent(&[identifier(&one), identifier(&two)]);
    pending.kill_and_plan(&project);
}

#[test]
fn r4_runtime_association_create_first_record_keeps_old_generation() {
    let (project, address, old) = runtime_replacement(true);
    let pending = project.start_create(".", &address);
    pending.assert_record(&[identifier(&old)]);
    assert_applied(&pending.state, PRODUCER);
    pending.kill_and_plan(&project);
}

#[test]
fn r5_runtime_association_delete_first_record_has_no_deposed_generation() {
    let (project, address, old) = runtime_replacement(false);
    let pending = project.start_create(".", &address);
    pending.assert_record(&[]);
    project.assert_cloud_absent(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn m1_moved_create_first_record_keeps_old_generation() {
    let (project, old) = replacement(&app("one", true), &moved_app(true), APP);
    let pending = project.start_create(".", "test.resource.app2");
    pending.assert_record(&[identifier(&old)]);
    assert!(
        find_row(&pending.state, APP).is_none(),
        "{:#}",
        pending.state
    );
    pending.kill_and_plan(&project);
}

#[test]
fn m2_moved_delete_first_record_has_no_deposed_generation() {
    let (project, old) = replacement(&app("one", false), &moved_app(false), APP);
    let pending = project.start_create(".", "test.resource.app2");
    pending.assert_record(&[]);
    assert!(
        find_row(&pending.state, APP).is_none(),
        "{:#}",
        pending.state
    );
    project.assert_cloud_absent(&[identifier(&old)]);
    pending.kill_and_plan(&project);
}

#[test]
fn i1_import_beside_unanswered_create_keeps_the_record() {
    let (project, identifier) = import_fixture();
    project.write_main(&import_with_app(&identifier));
    let mut pending = project.start_create(".", APP);
    let first_record = pending.assert_record(&[]).clone();
    pending.wait_for_applied(&project, "test.resource.ext");
    assert_eq!(
        assert_applied(&pending.state, "test.resource.ext")["current"]["identifier"],
        identifier
    );
    assert_eq!(pending.assert_record(&[]), &first_record);
    pending.kill_and_plan(&project);
}

#[test]
fn i1_released_create_and_import_become_applied() {
    let (project, identifier) = import_fixture();
    project.write_main(&import_with_app(&identifier));
    let pending = project.start_create(".", APP);
    pending.assert_record(&[]);
    let state = pending.release(&project);
    assert_applied(&state, APP);
    assert_eq!(
        assert_applied(&state, "test.resource.ext")["current"]["identifier"],
        identifier
    );
    assert_eq!(state["resources"].as_array().unwrap().len(), 2);
}

#[test]
fn i2_imported_child_is_applied_while_sibling_create_is_unanswered() {
    let (mut project, identifier) = import_fixture();
    project.generated_strings = r#"["a","b"]"#;
    project.write_main(&format!(
        "{}import {{ to = mock.test.resource \"kids.a\" id = \"{identifier}\" }}\n",
        children("p1", "", false)
    ));
    let mut pending = project.start_create(".", "test.resource.kids.b");
    let first_record = pending.assert_record(&[]).clone();
    assert_applied(&pending.state, PRODUCER);
    pending.wait_for_applied(&project, KID);
    assert_eq!(
        assert_applied(&pending.state, KID)["current"]["identifier"],
        identifier
    );
    assert_eq!(pending.assert_record(&[]), &first_record);
    pending.kill_and_plan(&project);
}

fn observed_apply_output(project: &Project, command: &mut Command) -> Output {
    struct ReapChild(Child);
    impl Drop for ReapChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let stdout = project.root.join("observed-apply.stdout");
    let stderr = project.root.join("observed-apply.stderr");
    let mut child = ReapChild(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(fs::File::create(&stdout).unwrap()))
            .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
            .spawn()
            .expect("spawn observed apply"),
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("poll observed apply") {
            break status;
        }
        // wall-clock-ok: hang guard for a real child waiting on record-write acknowledgement.
        assert!(
            Instant::now() < deadline,
            "observed apply did not exit\nstdout:\n{}\nstderr:\n{}",
            fs::read_to_string(&stdout).unwrap_or_default(),
            fs::read_to_string(&stderr).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(10));
    };
    Output {
        status,
        stdout: fs::read(stdout).unwrap(),
        stderr: fs::read(stderr).unwrap(),
    }
}

fn apply_with_entry_snapshot(project: &Project, mode: &str) -> (Output, Value) {
    let snapshot = project.root.join("create-entry.json");
    let output = observed_apply_output(
        project,
        project
            .apply_command(".")
            .env("CARINA_MOCK_CREATE_MODE", mode)
            .env("CARINA_MOCK_CREATE_ENTRY_STATE_PATH", project.state_path())
            .env("CARINA_MOCK_CREATE_ENTRY_SNAPSHOT_PATH", &snapshot),
    );
    let bytes = fs::read(&snapshot).unwrap_or_else(|error| {
        panic!(
            "provider did not capture entry state: {error}\n{}",
            output_text(&output)
        )
    });
    let state = serde_json::from_slice(&bytes).expect("decode provider-entry snapshot");
    (output, state)
}

fn assert_entry_record<'a>(state: &'a Value, address: &str, deposed: &[&str]) -> &'a Value {
    let record = row(state, address);
    assert_eq!(
        record["current"]["kind"], "create_outcome_unknown",
        "the record must be on disk when provider.create is entered\n{state:#}"
    );
    assert!(
        record["current"]["started_at"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "the entry record must identify this create attempt\n{record:#}"
    );
    assert_deposed(record, deposed);
    record
}

fn assert_no_create_records(state: &Value) {
    if let Some(rows) = state["resources"].as_array() {
        assert!(
            rows.iter()
                .all(|row| row["current"]["kind"] != "create_outcome_unknown"),
            "a not-created answer must remove the pre-send record\n{state:#}"
        );
    }
}

fn assert_not_created(output: &Output) {
    let text = output_text(output);
    assert!(!output.status.success(), "create must fail\n{text}");
    assert!(
        text.contains("builtin mock returned a not-created create verdict"),
        "the provider must have answered not created\n{text}"
    );
}

#[test]
fn p1_provider_entry_snapshot_already_contains_create_record() {
    let project = Project::new(&app("one", false));
    let (output, entry) = apply_with_entry_snapshot(&project, "success");
    assert_success("plain create with entry snapshot", &output);
    assert_entry_record(&entry, APP, &[]);
    assert_applied(&project.state(), APP);
}

#[test]
fn d1_provider_entry_snapshot_contains_record_without_deleted_generation() {
    let (project, old) = replacement(&app("one", false), &app("two", false), APP);
    let (output, entry) = apply_with_entry_snapshot(&project, "success");
    assert_success("delete-first create with entry snapshot", &output);
    assert_entry_record(&entry, APP, &[]);
    project.assert_cloud_absent(&[identifier(&old)]);
    assert_deposed(assert_applied(&project.state(), APP), &[]);
}

#[test]
fn p1_not_created_removes_record_and_leaves_no_row() {
    let project = Project::new(&app("one", false));
    let (output, entry) = apply_with_entry_snapshot(&project, "not_created");
    assert_not_created(&output);
    let final_state = project.state();
    assert_no_create_records(&final_state);
    assert!(find_row(&final_state, APP).is_none(), "{final_state:#}");
    assert_entry_record(&entry, APP, &[]);
}

#[test]
fn c1_not_created_removes_record_and_restores_old_current_exactly() {
    let (project, old) = replacement(&app("one", true), &app("two", true), APP);
    let (output, entry) = apply_with_entry_snapshot(&project, "not_created");
    assert_not_created(&output);
    let final_state = project.state();
    assert_no_create_records(&final_state);
    assert_eq!(assert_applied(&final_state, APP), &old);
    let cloud: Value = serde_json::from_slice(&fs::read(&project.mock_state).unwrap()).unwrap();
    assert!(cloud["states"].get(identifier(&old)).is_some(), "{cloud:#}");
    assert_entry_record(&entry, APP, &[identifier(&old)]);
}

#[test]
fn d1_not_created_removes_record_without_resurrecting_deleted_current() {
    let (project, old) = replacement(&app("one", false), &app("two", false), APP);
    let (output, entry) = apply_with_entry_snapshot(&project, "not_created");
    assert_not_created(&output);
    let final_state = project.state();
    assert_no_create_records(&final_state);
    assert!(find_row(&final_state, APP).is_none(), "{final_state:#}");
    project.assert_cloud_absent(&[identifier(&old)]);
    assert_entry_record(&entry, APP, &[]);
}

#[test]
fn p1_unwritable_local_backend_prevents_every_provider_create() {
    use std::os::unix::fs::PermissionsExt;

    struct RestorePermissions(PathBuf, fs::Permissions);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, self.1.clone())
                .expect("restore state directory permissions");
        }
    }

    let project = Project::new(&format!(
        "{}{}",
        app("one", false),
        resource("other", r#"name = "other""#, false)
    ));
    let directory = project.root.join("readonly-state");
    fs::create_dir(&directory).unwrap();
    fs::write(
        project.root.join("backend.crn"),
        "backend local { path = \"readonly-state/carina.state.json\" }\n",
    )
    .unwrap();
    fs::remove_file(project.root.join("carina-backend.lock")).unwrap();
    assert_success(
        "initialize unwritable-backend fixture",
        &project.run(&["init", "."]),
    );
    let _restore = RestorePermissions(
        directory.clone(),
        fs::metadata(&directory).unwrap().permissions(),
    );
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
    let probe = directory.join("permission-probe");
    match fs::write(&probe, b"probe") {
        Err(error) => assert_eq!(error.kind(), ErrorKind::PermissionDenied),
        Ok(()) => {
            fs::remove_file(probe).unwrap();
            eprintln!("skipping permission-based fixture: this user can write through mode 0500");
            return;
        }
    }

    let snapshot = project.root.join("unexpected-create-entry.json");
    let output = observed_apply_output(
        &project,
        project
            .apply_command(".")
            .env(
                "CARINA_MOCK_CREATE_ENTRY_STATE_PATH",
                directory.join("carina.state.json"),
            )
            .env("CARINA_MOCK_CREATE_ENTRY_SNAPSHOT_PATH", &snapshot),
    );
    let text = output_text(&output);
    assert!(!output.status.success(), "state write must fail\n{text}");
    assert!(text.contains("Failed to replace state file"), "{text}");
    assert!(
        !snapshot.exists(),
        "no create may enter the provider after its record write fails\n{text}"
    );
    assert!(
        !project.mock_state.exists(),
        "no cloud object may be created"
    );
}
