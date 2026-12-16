//! Process-level regressions for upstream loading during state refresh (carina#4675).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

const BACKEND: &str = "backend local { path = \"carina.state.json\" }\n";

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("CARINA_MOCK_STATE_FILE", project.join("mock-state.json"))
        .env(
            "CARINA_MOCK_REFERENCE_TABLE",
            json!({
                "k-1": { "Ok": { "Resolved": "k-1" } },
                "k-2": { "Ok": { "Resolved": "k-2" } },
            })
            .to_string(),
        )
        .args(args)
        .output()
        .expect("run carina")
}

fn output_text(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn run_success(project: &Path, args: &[&str]) {
    let output = run(project, args);
    assert_eq!(
        output.status.code(),
        Some(0),
        "carina {args:?} in {} failed ({}):\n{}",
        project.display(),
        output.status,
        output_text(&output),
    );
}

fn assert_refresh_succeeded(output: &Output) {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(!text.contains("not written"), "{text}");
    assert!(!text.contains("Error:"), "{text}");
}

fn assert_export_not_written(output: &Output, diagnostic: &str) {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.trim() == diagnostic),
        "{text}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("1 export not written to state: x"),
        "{text}"
    );
    assert!(!text.contains("cannot serialize"), "{text}");
}

struct Fixture {
    root: tempfile::TempDir,
    base: PathBuf,
    up: PathBuf,
}

impl Fixture {
    fn new(up_exports: &str) -> Self {
        Self::with_main(up_exports, "")
    }

    fn with_main(up_exports: &str, extra_main: &str) -> Self {
        Self::with_module(up_exports, extra_main, None)
    }

    fn with_module(up_exports: &str, extra_main: &str, module_main: Option<&str>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        if let Some(module_main) = module_main {
            let module = root.path().join("mod");
            fs::create_dir(&module).expect("create module directory");
            fs::write(module.join("main.crn"), module_main).expect("write module configuration");
        }
        let base = root.path().join("base");
        let up = root.path().join("up");
        for project in [&base, &up] {
            fs::create_dir(project).expect("create project directory");
            fs::write(project.join("backend.crn"), BACKEND).expect("write backend configuration");
        }
        fs::write(base.join("exports.crn"), "exports { x = r.key }\n")
            .expect("write upstream exports");
        fs::write(up.join("exports.crn"), up_exports).expect("write downstream exports");

        let fixture = Self { root, base, up };
        fixture.write_base("k-1");
        fixture.write_up_main(extra_main);
        run_success(&fixture.base, &["init"]);
        run_success(&fixture.up, &["init"]);
        fixture.apply_base();
        fixture
    }

    fn with_data_source() -> Self {
        let fixture = Self::with_main("", "let q = read mock.iam.Roles { name_regex = base.x }");
        fs::write(
            fixture.up.join("mock-state.json"),
            json!({
                "version": 3,
                "states": {},
                "data_sources": {
                    "iam.Roles.q": {
                        "names_from_name_regex": true,
                        "names": ["unresolved-input"],
                    },
                },
            })
            .to_string(),
        )
        .expect("seed mock data source");
        fixture
    }

    fn write_base(&self, key: &str) {
        fs::write(
            self.base.join("main.crn"),
            format!(
                "provider mock {{}}\n\
                 let r = mock.test.reference {{ name = \"u\" key = \"{key}\" }}\n"
            ),
        )
        .expect("write upstream configuration");
    }

    fn write_up_main(&self, extra_main: &str) {
        fs::write(
            self.up.join("main.crn"),
            format!(
                "provider mock {{}}\n\
                 let base = upstream_state {{ source = \"../base\" }}\n\
                 mock.example.consumer {{ plain = \"q\" }}\n\
                 {extra_main}\n"
            ),
        )
        .expect("write downstream configuration");
    }

    fn add_unused_upstream(&self) -> PathBuf {
        let other = self.root.path().join("other");
        fs::create_dir(&other).expect("create unrelated upstream directory");
        for (name, contents) in [
            ("main.crn", "provider mock {}\n"),
            ("exports.crn", "exports { x = \"unused\" }\n"),
            ("backend.crn", BACKEND),
        ] {
            fs::write(other.join(name), contents).expect("write unrelated upstream configuration");
        }
        run_success(&other, &["init"]);
        run_success(&other, &["apply", "--auto-approve"]);
        self.write_up_main("let other = upstream_state { source = \"../other\" }");
        other
    }

    fn apply_base(&self) {
        run_success(&self.base, &["apply", "--auto-approve"]);
    }

    fn apply_up(&self) -> Value {
        run_success(&self.up, &["apply", "--auto-approve"]);
        self.state()
    }

    fn remove_base_state(&self) {
        fs::rename(
            self.base.join("carina.state.json"),
            self.base.join("carina.state.json.saved"),
        )
        .expect("move upstream state away");
    }

    fn state(&self) -> Value {
        serde_json::from_slice(
            &fs::read(self.up.join("carina.state.json")).expect("read downstream state"),
        )
        .expect("valid downstream state JSON")
    }

    fn assert_refreshed_state(&self, before: &Value, expected_exports: Value, output: &Output) {
        let after = self.state();
        // State omits the exports field when the configuration has no exports.
        let exports = after.get("exports").cloned().unwrap_or(json!({}));
        assert_eq!(exports, expected_exports, "{after:#}");
        let previous_serial = before["serial"].as_u64().expect("previous state serial");
        let serial = after["serial"].as_u64().expect("refreshed state serial");
        assert!(
            serial > previous_serial,
            "refresh must save state: serial {previous_serial} -> {serial}\n{}",
            output_text(output),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("State refreshed:"),
            "{}",
            output_text(output)
        );
        assert!(
            stdout.contains(&format!("State saved (serial: {serial})")),
            "{}",
            output_text(output),
        );
    }
}

#[test]
fn state_refresh_writes_current_upstream_reference() {
    let fixture = Fixture::new("exports { x = base.x }\n");
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1" }));
    fixture.write_base("k-2");
    fixture.apply_base();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    fixture.assert_refreshed_state(&before, json!({ "x": "k-2" }), &output);
}

#[test]
fn state_refresh_writes_current_upstream_interpolation() {
    let fixture = Fixture::new(r#"exports { x = "id-${base.x}" }"#);
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "id-k-1" }));
    fixture.write_base("k-2");
    fixture.apply_base();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    fixture.assert_refreshed_state(&before, json!({ "x": "id-k-2" }), &output);
}

#[test]
fn state_refresh_writes_current_upstream_function_call() {
    let fixture = Fixture::new("exports { x = upper(base.x) }\n");
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "K-1" }));
    fixture.write_base("k-2");
    fixture.apply_base();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    fixture.assert_refreshed_state(&before, json!({ "x": "K-2" }), &output);
}

#[test]
fn state_refresh_writes_module_output_from_current_upstream_argument() {
    let fixture = Fixture::with_module(
        "exports { x = i.o }\n",
        "let m = use { source = '../mod' }\nlet i = m { a = base.x }",
        Some("arguments {\n  a: String\n}\nattributes {\n  o = a\n}\n"),
    );
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1" }));
    fixture.write_base("k-2");
    fixture.apply_base();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    fixture.assert_refreshed_state(&before, json!({ "x": "k-2" }), &output);
}

#[test]
fn state_refresh_writes_current_upstream_coalesce() {
    let fixture = Fixture::new(r#"exports { x = base.x ?? "fallback" }"#);
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1" }));
    fixture.write_base("k-2");
    fixture.apply_base();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    fixture.assert_refreshed_state(&before, json!({ "x": "k-2" }), &output);
}

#[test]
fn state_refresh_preserves_upstream_coalesce_export_when_state_is_missing() {
    let fixture = Fixture::new(r#"exports { x = base.x ?? "fallback" }"#);
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1" }));
    fixture.remove_base_state();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_export_not_written(
        &output,
        "! export x not written: unresolved coalesce expression",
    );
    // A missing upstream must keep the stored export instead of writing the fallback.
    fixture.assert_refreshed_state(&before, json!({ "x": "k-1" }), &output);
}

#[test]
fn state_refresh_preserves_upstream_export_when_state_is_missing() {
    let fixture = Fixture::new("exports { x = base.x }\n");
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1" }));
    fixture.remove_base_state();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_export_not_written(
        &output,
        "! export x not written: unresolved reference base.x",
    );
    fixture.assert_refreshed_state(&before, json!({ "x": "k-1" }), &output);
}

#[test]
fn state_refresh_reads_data_source_with_upstream_input() {
    let fixture = Fixture::with_data_source();
    fs::write(fixture.up.join("exports.crn"), "exports { x = q.names }\n")
        .expect("export the data source's input-dependent result");
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": ["k-1"] }));

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    let text = output_text(&output);
    assert!(!text.contains("skipped refreshing data source"), "{text}");
    // Refresh progress only prints the read's name and timing. The mock's
    // names_from_name_regex result exposes the actual provider input instead.
    fixture.assert_refreshed_state(&before, json!({ "x": ["k-1"] }), &output);
}

#[test]
fn state_refresh_skips_data_source_when_upstream_state_is_missing() {
    let fixture = Fixture::with_data_source();
    let before = fixture.apply_up();
    fixture.remove_base_state();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "Warning: skipped refreshing data source mock.iam.Roles.q because its inputs depend on missing or deferred state bindings: base.x"
        ),
        "{}",
        output_text(&output),
    );
    fixture.assert_refreshed_state(&before, json!({}), &output);
}

#[test]
fn state_refresh_ignores_unused_upstream_without_state() {
    let fixture = Fixture::new("exports { x = base.x }\n");
    let other = fixture.add_unused_upstream();
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1" }));
    fixture.write_base("k-2");
    fixture.apply_base();

    fs::rename(
        other.join("carina.state.json"),
        other.join("carina.state.json.saved"),
    )
    .expect("move unrelated upstream state away");

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    fixture.assert_refreshed_state(&before, json!({ "x": "k-2" }), &output);
}

fn assert_refresh_preserves_exports_after_upstream_drops_y(y_expression: &str, y_diagnostic: &str) {
    let fixture = Fixture::new("");
    fs::write(
        fixture.base.join("exports.crn"),
        "exports { x = r.key  y = r.key }\n",
    )
    .expect("publish both upstream exports");
    fixture.apply_base();
    fs::write(
        fixture.up.join("exports.crn"),
        format!("exports {{ x = base.x  y = {y_expression} }}\n"),
    )
    .expect("write downstream exports");
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1", "y": "k-1" }));

    fs::write(fixture.base.join("exports.crn"), "exports { x = r.key }\n")
        .expect("drop upstream export y");
    fixture.write_base("k-2");
    fixture.apply_base();
    let base_state: Value = serde_json::from_slice(
        &fs::read(fixture.base.join("carina.state.json")).expect("read upstream state"),
    )
    .expect("valid upstream state JSON");
    assert_eq!(base_state["exports"], json!({ "x": "k-2" }));

    let output = run(&fixture.up, &["state", "refresh"]);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for diagnostic in [
        "! export x not written: unresolved reference base.x",
        y_diagnostic,
    ] {
        assert!(
            stdout.lines().any(|line| line.trim() == diagnostic),
            "{text}"
        );
    }
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("2 exports not written to state: x, y"),
        "{text}"
    );
    assert!(!text.contains("cannot serialize"), "{text}");
    // Admission installs a complete snapshot per upstream binding. Omit the
    // whole binding so y stays unknown, including inside `??`; x stays stored.
    fixture.assert_refreshed_state(&before, json!({ "x": "k-1", "y": "k-1" }), &output);
}

#[test]
fn state_refresh_preserves_exports_when_upstream_export_key_is_missing() {
    assert_refresh_preserves_exports_after_upstream_drops_y(
        "base.y",
        "! export y not written: unresolved reference base.y",
    );
}

#[test]
fn state_refresh_preserves_coalesce_export_when_upstream_export_key_is_missing() {
    assert_refresh_preserves_exports_after_upstream_drops_y(
        r#"base.y ?? "fallback""#,
        "! export y not written: unresolved coalesce expression",
    );
}

#[test]
fn state_refresh_rejects_invalid_upstream_export_value_without_saving() {
    let fixture = Fixture::new("exports { x = base.x }\n");
    fs::write(
        fixture.base.join("exports.crn"),
        "exports { x: String = r.key }\n",
    )
    .expect("declare the upstream export type");
    fixture.apply_base();
    let before = fixture.apply_up();
    assert_eq!(before["exports"], json!({ "x": "k-1" }));
    let state_path = fixture.up.join("carina.state.json");
    let before_bytes = fs::read(&state_path).expect("read downstream state");

    let base_state_path = fixture.base.join("carina.state.json");
    let mut base_state: Value =
        serde_json::from_slice(&fs::read(&base_state_path).expect("read upstream state"))
            .expect("valid upstream state JSON");
    base_state["exports"]["x"] = json!(5);
    fs::write(
        &base_state_path,
        serde_json::to_vec_pretty(&base_state).expect("encode invalid upstream export"),
    )
    .expect("write invalid upstream export");

    let plan = run(&fixture.up, &["plan"]);
    let plan_text = output_text(&plan);
    assert_eq!(plan.status.code(), Some(1), "{plan_text}");
    let plan_stderr = String::from_utf8_lossy(&plan.stderr);
    assert!(
        plan_stderr.contains("upstream export 'base.x'"),
        "{plan_text}"
    );
    assert!(
        plan_stderr.contains("expected String, got int"),
        "{plan_text}"
    );

    let output = run(&fixture.up, &["state", "refresh"]);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert_eq!(output.stderr, plan.stderr, "{text}\nplan:\n{plan_text}");
    assert!(!text.contains("State refreshed:"), "{text}");
    assert!(!text.contains("State saved (serial:"), "{text}");
    let after = fixture.state();
    assert_eq!(after["serial"], before["serial"], "{text}");
    assert_eq!(after["exports"], before["exports"], "{text}");
    assert_eq!(
        fs::read(&state_path).expect("read unchanged downstream state"),
        before_bytes,
        "{text}"
    );
}

#[test]
fn state_refresh_rejects_broken_upstream_source_without_saving() {
    let fixture = Fixture::new("exports { x = base.x }\n");
    let before = fixture.apply_up();
    let state_path = fixture.up.join("carina.state.json");
    let before_bytes = fs::read(&state_path).expect("read downstream state");
    fs::rename(&fixture.base, fixture.root.path().join("base-moved"))
        .expect("move upstream source away");

    let output = run(&fixture.up, &["state", "refresh"]);
    let text = output_text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("upstream_state 'base': cannot resolve source '../base':"),
        "{text}"
    );
    assert!(!text.contains("State refreshed:"), "{text}");
    assert!(!text.contains("State saved (serial:"), "{text}");
    assert_eq!(fixture.state()["serial"], before["serial"], "{text}");
    assert_eq!(fixture.state()["exports"], before["exports"], "{text}");
    assert_eq!(
        fs::read(&state_path).expect("read unchanged downstream state"),
        before_bytes,
        "{text}"
    );
}

fn assert_refresh_skips_data_source_after_upstream_drops_x(input: &str) {
    let fixture = Fixture::with_data_source();
    fixture.write_up_main(&format!(
        "let q = read mock.iam.Roles {{ name_regex = {input} }}"
    ));
    let before = fixture.apply_up();
    fs::write(fixture.base.join("exports.crn"), "exports { y = r.key }\n")
        .expect("drop upstream export x");
    fixture.apply_base();

    let output = run(&fixture.up, &["state", "refresh"]);
    assert_refresh_succeeded(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "Warning: skipped refreshing data source mock.iam.Roles.q because its inputs depend on missing or deferred state bindings: base.x"
        ),
        "{}",
        output_text(&output),
    );
    fixture.assert_refreshed_state(&before, json!({}), &output);
}

#[test]
fn state_refresh_skips_data_source_when_upstream_export_key_is_missing() {
    assert_refresh_skips_data_source_after_upstream_drops_x("base.x");
}

#[test]
fn state_refresh_skips_coalesced_data_source_when_upstream_export_key_is_missing() {
    assert_refresh_skips_data_source_after_upstream_drops_x(r#"base.x ?? "fallback""#);
}
