//! Completed reads are observations, while deferred reads remain plan actions (#4667).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Scenario {
    _temp: TempDir,
    project: PathBuf,
}

impl Scenario {
    fn new(fixture: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        copy_fixture(&fixtures().join(fixture), &project);
        let scenario = Self {
            _temp: temp,
            project,
        };
        scenario.ok(&["init", "."]);
        if fixture == "reads_module" {
            let plan = scenario.json();
            let identity = plan["data_source_values"][0]["data_source"]["id"]["identity"]
                .as_str()
                .or_else(|| {
                    plan["plan"]["effects"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find_map(|effect| effect["Read"]["resource"]["id"]["identity"].as_str())
                })
                .expect("module read identity");
            let mut seed = scenario.seed();
            seed["data_sources"][format!("iam.Roles.{identity}")] = json!({"names": ["n1", "n2"]});
            scenario.write_seed(&seed);
        }
        scenario
    }

    fn command(&self, args: &[&str]) -> Output {
        self.command_with_environment(args, &[])
    }

    fn command_with_environment(&self, args: &[&str], environment: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CARINA_MOCK_") {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.project)
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.project.join("mock-provider-state.json"),
            )
            .env("CARINA_MOCK_OP_LOG", self.project.join("operations.log"))
            .envs(environment.iter().copied())
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.command(args);
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.ok(&["plan", "--json", "."])).unwrap()
    }
    fn apply(&self) -> String {
        self.ok(&["apply", "--auto-approve", "--lock=false", "."])
    }
    fn plan(&self) -> String {
        plan_body(&self.ok(&["plan", "."]))
    }
    fn seed(&self) -> Value {
        serde_json::from_slice(&fs::read(self.project.join("mock-provider-state.json")).unwrap())
            .unwrap()
    }
    fn write_seed(&self, seed: &Value) {
        fs::write(
            self.project.join("mock-provider-state.json"),
            serde_json::to_vec_pretty(seed).unwrap(),
        )
        .unwrap();
    }
    fn edit(&self, file: &str, old: &str, new: &str) {
        let path = self.project.join(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(old), "missing fixture edit {old}");
        fs::write(path, text.replace(old, new)).unwrap();
    }
    fn update(&self) {
        self.edit(
            "main.crn",
            "name = \"x\"",
            "name = \"x\" comment = \"changed\"",
        );
    }
    fn clear_operations(&self) {
        fs::write(self.project.join("operations.log"), "").unwrap();
    }
    fn operations(&self) -> String {
        fs::read_to_string(self.project.join("operations.log")).unwrap()
    }
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plan_display")
}

fn copy_fixture(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_fixture(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn plan_body(text: &str) -> String {
    let start = text
        .find("Execution Plan:")
        .or_else(|| text.find("State-only directive updates:"))
        .or_else(|| text.find("No changes. Infrastructure is up-to-date."))
        .unwrap_or_else(|| panic!("missing plan body: {text}"));
    text[start..]
        .split("\n\nPlan saved to")
        .next()
        .unwrap()
        .trim_end()
        .to_string()
}

fn snapshot(name: &str, text: &str) {
    let mut settings = insta::Settings::clone_current();
    settings.set_snapshot_path(fixtures());
    settings.set_prepend_module_to_snapshot(false);
    settings.bind(|| insta::assert_snapshot!(name, text));
}

fn action_tree(text: &str) -> &str {
    text.split("Data sources read during plan:").next().unwrap()
}

#[test]
fn completed_reads_case1_literal_no_changes_and_exitcode() {
    let scenario = Scenario::new("reads_literal");
    scenario.apply();
    for detail in ["full", "explicit", "none"] {
        let result = scenario.command(&["plan", "--detail", detail, "--detailed-exitcode", "."]);
        assert_eq!(result.status.code(), Some(0));
        let body = plan_body(&String::from_utf8(result.stdout).unwrap());
        assert_eq!(body, "No changes. Infrastructure is up-to-date.");
        snapshot("reads_case1", &body);
    }
}

#[test]
fn completed_reads_case2_update_live_and_saved_preview() {
    for saved in [false, true] {
        let scenario = Scenario::new("reads_literal");
        scenario.apply();
        scenario.update();
        let output = scenario.command(&["plan", "--detailed-exitcode", "."]);
        assert_eq!(output.status.code(), Some(2));
        let body = plan_body(&String::from_utf8(output.stdout).unwrap());
        assert!(!action_tree(&body).contains("mock.iam.Roles"), "{body}");
        assert!(body.contains("Data sources read during plan:\n\n  <= mock.iam.Roles q\n      name_regex: 'a'\n      names: ['n1', 'n2']"), "{body}");
        assert!(
            body.ends_with("Plan: 0 to add, 1 to change, 0 to destroy."),
            "{body}"
        );
        snapshot("reads_case2", &body);
        if saved {
            scenario.ok(&["plan", "--out", "saved.plan.json", "."]);
        }
        scenario.clear_operations();
        let applied = if saved {
            scenario.ok(&["apply", "--auto-approve", "--lock=false", "saved.plan.json"])
        } else {
            scenario.apply()
        };
        assert!(
            applied.contains("Apply complete! 1 changes applied."),
            "{applied}"
        );
        assert!(applied.contains("Data sources read during plan:\n\n  <= mock.iam.Roles q\n      name_regex: 'a'\n      names: ['n1', 'n2']"), "{applied}");
        assert!(
            !action_tree(&plan_body(&applied)).contains("mock.iam.Roles"),
            "{applied}"
        );
        let read_count = scenario
            .operations()
            .lines()
            .filter(|line| line.contains("read iam.Roles.q"))
            .count();
        assert_eq!(
            read_count,
            usize::from(!saved),
            "completed reads must never be dispatched by apply"
        );
    }
}

#[test]
fn completed_reads_case3_consumers_become_roots_and_exports_precede_reads() {
    let scenario = Scenario::new("reads_consumers");
    let body = scenario.plan();
    let tree = action_tree(&body);
    assert_eq!(
        tree.lines()
            .filter(|line| line.starts_with("  + mock.test.resource"))
            .count(),
        3,
        "{body}"
    );
    assert!(!tree.contains("mock.iam.Roles"), "{body}");
    for value in [
        "'c-n1'",
        "'f-n1'",
        "'f-n2'",
        "seen: list(String) = ['n1', 'n2']",
    ] {
        assert!(body.contains(value), "{body}");
    }
    assert!(body.find("Exports:").unwrap() < body.find("Data sources read during plan:").unwrap());
    snapshot("reads_case3", &body);
    scenario.apply();
    assert_eq!(scenario.plan(), "No changes. Infrastructure is up-to-date.");
}

#[test]
fn completed_reads_case4_new_upstream_stays_deferred() {
    let scenario = Scenario::new("reads_deferred");
    let body = scenario.plan();
    assert!(body.contains("<= mock.iam.Roles q (data source)"), "{body}");
    assert!(body.contains("name_regex: r.identifier"), "{body}");
    assert!(body.contains("1 to read, 2 to add"), "{body}");
    assert!(!body.contains("Data sources read during plan:"));
    snapshot("reads_case4", &body);
    assert!(
        scenario
            .apply()
            .contains("Apply complete! 3 changes applied.")
    );
    assert_eq!(scenario.plan(), "No changes. Infrastructure is up-to-date.");
}

#[test]
fn completed_reads_deferred_only_plan_preserves_base_detailed_exitcode() {
    let scenario = Scenario::new("reads_deferred");
    scenario.edit(
        "main.crn",
        "mock.test.resource { name = \"c-${q.names[0]}\" }",
        "",
    );
    let data_path = scenario.project.join("data.crn");
    let data = fs::read_to_string(&data_path).unwrap();
    fs::write(&data_path, "").unwrap();
    // A partial read-back proves this output is pending rather than absent.
    // Add the query after the partial create so setup has no failed consumer.
    let partial = scenario.command_with_environment(
        &["apply", "--auto-approve", "--lock=false", "."],
        &[
            ("CARINA_MOCK_PARTIAL_CREATE_FOR", "*"),
            ("CARINA_MOCK_PARTIAL_CREATE_MISSING", "identifier"),
        ],
    );
    assert_eq!(partial.status.code(), Some(2), "{partial:?}");
    fs::write(data_path, data).unwrap();
    let json = scenario.json();
    let effects = json["plan"]["effects"].as_array().unwrap();
    assert_eq!(effects.len(), 1, "{json}");
    assert!(effects[0].get("Read").is_some(), "{json}");
    let output = scenario.command(&["plan", "--detailed-exitcode", "."]);
    // Base 94d8d54d0 defines detailed exit codes by mutation_count(), which
    // excludes deferred reads as well as completed reads.
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let body = plan_body(&String::from_utf8(output.stdout).unwrap());
    assert!(
        body.contains("1 to read, 0 to add, 0 to change, 0 to destroy"),
        "{body}"
    );
    assert!(!body.contains("Data sources read during plan:"), "{body}");
}

#[test]
fn completed_reads_case6_chained_values_are_observations() {
    let scenario = Scenario::new("reads_chained");
    let body = scenario.plan();
    assert!(!action_tree(&body).contains("mock.iam.Roles"), "{body}");
    assert!(body.contains("name_regex: 'n1'"), "{body}");
    assert!(body.contains("names: ['chain']"), "{body}");
    assert_eq!(body.matches("  <= mock.iam.Roles").count(), 2);
    assert!(!body.contains("to read"));
    snapshot("reads_case6", &body);
    scenario.apply();
    assert_eq!(scenario.plan(), "No changes. Infrastructure is up-to-date.");
}

#[test]
fn completed_reads_case7_module_read_does_not_leave_empty_module_header() {
    let scenario = Scenario::new("reads_module");
    scenario.apply();
    scenario.update();
    let body = scenario.plan();
    assert!(!action_tree(&body).contains("module"), "{body}");
    assert!(!action_tree(&body).contains("mock.iam.Roles"), "{body}");
    assert!(body.contains("<= mock.iam.Roles m_"), "{body}");
    assert!(body.contains("names: ['n1', 'n2']"));
    // Module identities are deterministic in the checked-in directory shape.
    snapshot("reads_case7", &body);
}

#[test]
fn completed_reads_case8_changed_results_affect_consumers_and_export() {
    let scenario = Scenario::new("reads_consumers");
    scenario.apply();
    let mut seed = scenario.seed();
    seed["data_sources"]["iam.Roles.q"]["names"] = json!(["m1", "n2"]);
    scenario.write_seed(&seed);
    let body = scenario.plan();
    assert!(!action_tree(&body).contains("mock.iam.Roles"), "{body}");
    assert!(body.contains("2 to replace"), "{body}");
    assert!(body.contains("['n1', 'n2'] → ['m1', 'n2']"), "{body}");
    let reads = body.split("Data sources read during plan:").nth(1).unwrap();
    assert!(reads.contains("names: ['m1', 'n2']"));
    assert!(!reads.contains("→"));
    snapshot("reads_case8", &body);
}

#[test]
fn completed_reads_mixed_plan_keeps_one_deferred_action_and_exact_base_wire_bytes() {
    let scenario = Scenario::new("reads_mixed");
    scenario.ok(&["plan", "--out", "actual.plan.json", "."]);
    let actual = fs::read_to_string(scenario.project.join("actual.plan.json")).unwrap();
    let expected = fs::read_to_string(fixtures().join("reads_mixed/carina.v55.plan.json")).unwrap();
    assert_eq!(
        normalize_plan_bytes(&actual),
        expected,
        "--out bytes must match the format 55 golden"
    );
    let wire: Value = serde_json::from_str(&actual).unwrap();
    let json = scenario.json();
    assert_eq!(wire["plan"]["effects"], json["plan"]["effects"]);
    assert_eq!(wire["data_source_values"], json["data_source_values"]);
    assert_eq!(wire["version"], 55);
    let body = scenario.plan();
    assert!(body.contains("Plan: 1 to read, 1 to add"), "{body}");
    assert!(!action_tree(&body).contains("mock.iam.Roles q"), "{body}");
    assert!(action_tree(&body).contains("mock.iam.Roles later (data source)"));
    assert!(body.contains("Data sources read during plan:\n\n  <= mock.iam.Roles q"));
    snapshot("reads_mixed", &body);
    scenario.clear_operations();
    let applied = scenario.ok(&[
        "apply",
        "--auto-approve",
        "--lock=false",
        "actual.plan.json",
    ]);
    assert!(
        applied.contains("Apply complete! 2 changes applied."),
        "{applied}"
    );
    assert!(!scenario.operations().contains("read iam.Roles.q"));
    assert_eq!(
        scenario
            .operations()
            .matches("read iam.Roles.later")
            .count(),
        1
    );
}

fn normalize_plan_bytes(text: &str) -> String {
    // Rewrite only the four permitted top-level values; preserve all other bytes.
    let mut normalized = String::new();
    for line in text.split_inclusive('\n') {
        if line.starts_with("  \"timestamp\": ") {
            normalized.push_str("  \"timestamp\": \"<TIMESTAMP>\",\n");
        } else if line.starts_with("  \"source_path\": ") {
            normalized.push_str("  \"source_path\": \"<SOURCE>\",\n");
        } else if line.starts_with("  \"source_identity\": ") {
            normalized.push_str("  \"source_identity\": \"<SOURCE>\",\n");
        } else if line.starts_with("  \"carina_version\": ") {
            normalized.push_str("  \"carina_version\": \"<VERSION>\",\n");
        } else {
            normalized.push_str(line);
        }
    }
    normalized
}

#[test]
fn completed_reads_export_only_and_directive_only_plans_show_observations() {
    for directive in [false, true] {
        let scenario = Scenario::new("reads_literal");
        scenario.apply();
        if directive {
            scenario.edit(
                "main.crn",
                "name = \"x\"",
                "name = \"x\" directives { prevent_destroy = true }",
            );
        } else {
            fs::write(
                scenario.project.join("exports.crn"),
                "exports { seen: list(String) = q.names }\n",
            )
            .unwrap();
        }
        let body = scenario.plan();
        assert!(body.contains("Data sources read during plan:"), "{body}");
        assert!(!body.contains("to read"), "{body}");
        if directive {
            assert!(
                body.find("prevent_destroy").unwrap()
                    < body.find("Data sources read during plan:").unwrap()
            );
        } else {
            assert!(
                body.find("Exports:").unwrap()
                    < body.find("Data sources read during plan:").unwrap()
            );
        }
    }
}

#[test]
fn completed_reads_provider_outputs_are_real_values_and_protected_everywhere() {
    let scenario = Scenario::new("reads_outputs");
    let body = scenario.plan();
    assert!(body.contains("public_result: 'visible-output'"), "{body}");
    assert!(body.contains("token: (secret)"), "{body}");
    assert!(
        !body.contains("known after apply")
            || action_tree(&body).contains("identifier: (known after apply)")
    );
    assert!(
        !body
            .split("Data sources read during plan:")
            .nth(1)
            .unwrap()
            .contains("known after apply")
    );
    let json = scenario.ok(&["plan", "--json", "."]);
    scenario.ok(&["plan", "--image", "plan.svg", "."]);
    let svg = fs::read_to_string(scenario.project.join("plan.svg")).unwrap();
    for output in [&body, &json, &svg] {
        assert!(!output.contains("read-output-4667-plaintext"), "{output}");
    }
    assert!(
        svg.contains("visible-output"),
        "completed read values must be in the informational image section"
    );
    assert!(svg.contains("(secret)"));
    scenario.ok(&["plan", "--image", "plan.png", "."]);
    assert_eq!(
        &fs::read(scenario.project.join("plan.png")).unwrap()[..8],
        b"\x89PNG\r\n\x1a\n"
    );
    snapshot("reads_outputs", &body);
    let tui = render_pty(&scenario, &["plan", "--tui", "."]);
    assert!(!tui.contains("read-output-4667-plaintext"), "{tui}");
    assert!(!tui.contains("to read"), "{tui}");
    assert!(tui.contains("Data sources read during plan"), "{tui}");
    assert!(tui.contains("(secret)"), "{tui}");
    assert!(tui.contains("visible-output"), "{tui}");
    snapshot("reads_outputs_tui", &tui);
    scenario.ok(&["plan", "--out", "protected.plan.json", "."]);
    let wire = fs::read_to_string(scenario.project.join("protected.plan.json")).unwrap();
    assert!(!wire.contains("read-output-4667-plaintext"));
    let applied = scenario.apply();
    let reads = applied
        .split("Data sources read during plan:")
        .nth(1)
        .expect("live apply must preview completed reads");
    assert!(reads.contains("token: (secret)"), "{applied}");
    assert!(
        reads.contains("public_result: 'visible-output'"),
        "{applied}"
    );
    assert!(!applied.contains("read-output-4667-plaintext"), "{applied}");
}

#[test]
fn completed_reads_state_show_inventory_tui_remains_identical() {
    let scenario = Scenario::new("reads_literal");
    scenario.apply();
    let tui = render_pty(&scenario, &["state", "show", "--tui", "."]);
    assert!(
        tui.contains("1 to read"),
        "state inventory retains its established title: {tui}"
    );
    assert!(tui.contains("x-id"), "{tui}");
    snapshot("reads_state_inventory_tui", &tui);
}

fn render_pty(scenario: &Scenario, args: &[&str]) -> String {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use std::io::{Read, Write};
    use std::sync::mpsc;
    use std::time::Duration;

    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 32,
            cols: 140,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_carina"));
    command.args(args);
    command.cwd(&scenario.project);
    command.env("NO_COLOR", "1");
    command.env("TERM", "xterm-256color");
    command.env(
        "CARINA_MOCK_STATE_FILE",
        scenario.project.join("mock-provider-state.json"),
    );
    let mut child = pty.slave.spawn_command(command).unwrap();
    drop(pty.slave);
    let mut reader = pty.master.try_clone_reader().unwrap();
    let mut writer = pty.master.take_writer().unwrap();
    let (send, receive) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut bytes = [0; 8192];
        while let Ok(count) = reader.read(&mut bytes) {
            if count == 0 || send.send(bytes[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut parser = vt100::Parser::new(32, 140, 0);
    let mut selected_read = false;
    let rendered = loop {
        // wall-clock-ok: hang guard for a real PTY child process running the TUI.
        match receive.recv_timeout(Duration::from_secs(90)) {
            Ok(bytes) => {
                parser.process(&bytes);
                let screen = parser.screen().contents();
                assert!(!String::from_utf8_lossy(&bytes).contains("read-output-4667-plaintext"));
                if screen.contains("q/Esc") && screen.contains("quit") {
                    if args[0] == "plan" && !selected_read {
                        writer.write_all(b"jj").unwrap();
                        selected_read = true;
                    } else if args[0] != "plan" || screen.contains("visible-output") {
                        break screen;
                    }
                }
            }
            Err(error) => {
                child.kill().unwrap();
                panic!(
                    "TUI did not render: {error}: {}",
                    parser.screen().contents()
                );
            }
        }
    };
    writer.write_all(b"q").unwrap();
    assert!(child.wait().unwrap().success());
    thread.join().unwrap();
    rendered
}
