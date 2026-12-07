//! Process-level regressions for upstream export writeback (carina#4635).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("CARINA_MOCK_STATE_FILE", project.join("mock-state.json"))
        .env(
            "CARINA_MOCK_REFERENCE_TABLE",
            serde_json::json!({
                "k-1": { "Ok": { "Resolved": "k-1" } },
                "k-2": { "Ok": { "Resolved": "k-2" } },
            })
            .to_string(),
        )
        .args(args)
        .output()
        .expect("run carina")
}

fn run_success(project: &Path, args: &[&str]) {
    let output = run(project, args);
    assert!(
        output.status.success(),
        "carina {args:?} in {} failed ({}):\n{}{}",
        project.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

struct Fixture {
    _root: tempfile::TempDir,
    base: PathBuf,
    up: PathBuf,
}

impl Fixture {
    fn new(up_main: &str) -> Self {
        Self::with_module(up_main, None)
    }

    fn with_module(up_main: &str, module_main: Option<&str>) -> Self {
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
            fs::write(project.join("providers.crn"), "provider mock {}\n")
                .expect("write provider configuration");
            fs::write(
                project.join("backend.crn"),
                "backend local { path = 'carina.state.json' }\n",
            )
            .expect("write backend configuration");
        }
        fs::write(
            up.join("main.crn"),
            format!("let base = upstream_state {{ source = '../base' }}\n{up_main}\n"),
        )
        .expect("write downstream configuration");
        let fixture = Self {
            _root: root,
            base,
            up,
        };
        fixture.write_base("k-1");
        run_success(&fixture.base, &["init"]);
        run_success(&fixture.up, &["init"]);
        fixture.apply_base();
        fixture
    }

    fn write_base(&self, key: &str) {
        fs::write(
            self.base.join("main.crn"),
            format!(
                "let r = mock.test.reference {{ name = 'u' key = '{key}' }}\n\
                 exports {{ x = r.key }}\n"
            ),
        )
        .expect("write upstream configuration");
    }

    fn apply_base(&self) {
        run_success(&self.base, &["apply", "--auto-approve"]);
    }

    fn apply_up(&self) {
        run_success(&self.up, &["apply", "--auto-approve"]);
    }

    fn assert_exports(&self, expected: serde_json::Value) {
        let state: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(self.up.join("carina.state.json")).expect("read downstream state"),
        )
        .expect("valid downstream state JSON");
        assert_eq!(state["exports"], expected);
    }
}

const CONSUMER_AND_EXPORT: &str = r#"
mock.example.consumer { plain = base.x }
exports { x = base.x }
"#;

#[test]
fn export_only_apply_writes_upstream_reference() {
    let fixture = Fixture::new("exports { x = base.x }");
    fixture.apply_up();
    fixture.assert_exports(serde_json::json!({ "x": "k-1" }));
}

#[test]
fn resource_apply_writes_upstream_export() {
    let fixture = Fixture::new(CONSUMER_AND_EXPORT);
    fixture.apply_up();
    fixture.assert_exports(serde_json::json!({ "x": "k-1" }));
}

#[test]
fn export_only_apply_writes_upstream_interpolation() {
    let fixture = Fixture::new(r#"exports { y = "${base.x}-z" }"#);
    fixture.apply_up();
    fixture.assert_exports(serde_json::json!({ "y": "k-1-z" }));
}

fn assert_reapply_writes_changed_upstream_export(up_main: &str) {
    let fixture = Fixture::new(up_main);
    fixture.apply_up();
    fixture.assert_exports(serde_json::json!({ "x": "k-1" }));

    fixture.write_base("k-2");
    fixture.apply_base();
    fixture.apply_up();
    fixture.assert_exports(serde_json::json!({ "x": "k-2" }));
}

#[test]
fn reapply_writes_changed_upstream_export() {
    assert_reapply_writes_changed_upstream_export("exports { x = base.x }");
}

#[test]
fn resource_reapply_writes_changed_upstream_export() {
    assert_reapply_writes_changed_upstream_export(CONSUMER_AND_EXPORT);
}

fn assert_module_output_from_upstream_argument_is_written(expression: &str, expected: &str) {
    let module_main = format!(
        "arguments {{\n  a: String\n}}\n\
         attributes {{\n  o = {expression}\n}}\n"
    );
    let fixture = Fixture::with_module(
        "let m = use { source = '../mod' }\n\
         let i = m { a = base.x }\n\
         exports { x = i.o }",
        Some(&module_main),
    );
    fixture.apply_up();
    fixture.assert_exports(serde_json::json!({ "x": expected }));
}

#[test]
fn module_output_from_upstream_argument_is_written() {
    assert_module_output_from_upstream_argument_is_written("a", "k-1");
}

#[test]
fn module_output_from_upstream_argument_interpolation_is_written() {
    assert_module_output_from_upstream_argument_is_written(r#""${a}-m""#, "k-1-m");
}

#[test]
fn module_output_from_upstream_argument_function_is_written() {
    assert_module_output_from_upstream_argument_is_written("upper(a)", "K-1");
}

#[test]
fn state_refresh_keeps_stored_upstream_export_until_4675() {
    let fixture = Fixture::new(CONSUMER_AND_EXPORT);
    fixture.apply_up();
    fixture.assert_exports(serde_json::json!({ "x": "k-1" }));

    fixture.write_base("k-2");
    fixture.apply_base();

    // carina#4675: refresh does not load upstreams yet, so it reports the
    // unresolved export and preserves the value stored by the successful apply.
    let output = run(&fixture.up, &["state", "refresh"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !output.status.success(),
        "state refresh unexpectedly succeeded:\n{stdout}"
    );
    assert!(
        stdout.contains("! export x not written: unresolved reference base.x"),
        "state refresh did not report the unresolved upstream export:\n{stdout}{}",
        String::from_utf8_lossy(&output.stderr),
    );
    fixture.assert_exports(serde_json::json!({ "x": "k-1" }));
}
