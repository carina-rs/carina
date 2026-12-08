//! Static admission of deferred resource bodies (carina#4428).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const INT_EXPORT: &str = "exports { names: list(Int) = [7] }\n";

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("CARINA_MOCK_STATE_FILE", project.join("mock-state.json"))
        .env("CARINA_MOCK_OP_LOG", project.join("operations.log"))
        .args(args)
        .output()
        .expect("run carina")
}

fn output_text(output: &Output) -> String {
    format!(
        "exit: {}\nstdout:\n{}stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn run_success(project: &Path, args: &[&str]) {
    let output = run(project, args);
    assert!(
        output.status.success(),
        "carina {args:?} in {}:\n{}",
        project.display(),
        output_text(&output),
    );
}

struct Fixture {
    _root: tempfile::TempDir,
    down: PathBuf,
}

impl Fixture {
    fn new(exports: &str, assignment: &str) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let up = root.path().join("up");
        let down = root.path().join("down");
        for project in [&up, &down] {
            fs::create_dir(project).expect("create project directory");
            fs::write(project.join("providers.crn"), "provider mock {}\n")
                .expect("write provider configuration");
            fs::write(
                project.join("backend.crn"),
                "backend local { path = 'carina.state.json' }\n",
            )
            .expect("write backend configuration");
        }
        fs::write(up.join("main.crn"), exports).expect("write upstream configuration");
        fs::write(
            down.join("main.crn"),
            format!(
                "let up = upstream_state {{ source = '../up' }}\n\
                 let c = for (_, n) in up.names {{\n  mock.example.consumer {{\n    {assignment}\n  }}\n}}\n",
            ),
        )
        .expect("write downstream configuration");
        run_success(&up, &["init"]);
        run_success(&down, &["init"]);
        run_success(&up, &["apply", "--auto-approve"]);
        Self { _root: root, down }
    }

    fn observe(&self, args: &[&str]) -> Output {
        let output = run(&self.down, args);
        eprintln!("carina {args:?}:\n{}", output_text(&output));
        output
    }

    fn assert_no_provider_calls(&self) {
        let log = match fs::read_to_string(self.down.join("operations.log")) {
            Ok(log) => log,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => panic!("read provider operation log: {error}"),
        };
        assert!(
            log.is_empty(),
            "the static body mismatch must precede provider operations:\n{log}",
        );
    }
}

fn assert_mismatch(output: &Output, slot: &str) {
    let text = output_text(output);
    assert!(
        !output.status.success(),
        "missing static rejection:\n{text}"
    );
    for expected in [slot, "expected String, got Int"] {
        assert!(text.contains(expected), "missing {expected:?}:\n{text}");
    }
    assert!(
        !text.contains("resolved value constraint failed"),
        "the loop body must fail statically, before expansion into c[0]:\n{text}",
    );
}

fn assert_body_location(output: &Output) {
    let text = output_text(output);
    assert!(
        text.contains("main.crn:4") || text.contains("main.crn at line 4"),
        "the diagnostic must locate `plain = n` in the loop body:\n{text}",
    );
}

#[test]
fn declared_int_loop_body_validate_reports_slot_mismatch() {
    let fixture = Fixture::new(INT_EXPORT, "plain = n");
    let output = fixture.observe(&["validate"]);
    assert_mismatch(&output, "plain");
    assert_body_location(&output);
    fixture.assert_no_provider_calls();
}

#[test]
fn declared_int_loop_body_validate_json_locates_assignment() {
    let fixture = Fixture::new(INT_EXPORT, "plain = n");
    let output = fixture.observe(&["validate", "--json"]);
    assert_mismatch(&output, "plain");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("validate JSON");
    assert_eq!(json["status"], "error", "{json}");
    let errors = json["errors"].as_array().expect("diagnostic array");
    let mismatch = errors
        .iter()
        .find(|error| {
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains("expected String, got Int"))
        })
        .unwrap_or_else(|| panic!("missing loop-body diagnostic: {json}"));
    assert_eq!(mismatch["severity"], "error", "{json}");
    assert!(
        mismatch["location"]["file"]
            .as_str()
            .is_some_and(|file| file.ends_with("main.crn")),
        "{json}",
    );
    let range = &mismatch["location"]["range"];
    assert_eq!(range["start"]["line"], 4, "{json}");
    assert_eq!(range["end"]["line"], 4, "{json}");
    let start = range["start"]["column"].as_u64().expect("start column");
    let end = range["end"]["column"].as_u64().expect("end column");
    assert!(
        5 <= start && start < end && end <= 14,
        "the diagnostic must lie within `plain = n`, rather than the iterable: {json}",
    );
    fixture.assert_no_provider_calls();
}

#[test]
fn declared_int_loop_body_plan_uses_static_diagnostic_before_provider_calls() {
    let fixture = Fixture::new(INT_EXPORT, "plain = n");
    let output = fixture.observe(&["plan"]);
    assert_mismatch(&output, "plain");
    assert_body_location(&output);
    let text = output_text(&output);
    assert!(
        !text.contains("Using mock provider") && !text.contains("Refreshing state..."),
        "the body diagnostic must precede provider initialization and refresh:\n{text}",
    );
    fixture.assert_no_provider_calls();
}

#[test]
fn declared_string_loop_body_validate_accepts_matching_slot() {
    let fixture = Fixture::new("exports { names: list(String) = ['a'] }\n", "plain = n");
    let output = fixture.observe(&["validate"]);
    assert!(output.status.success(), "{}", output_text(&output));
    fixture.assert_no_provider_calls();
}

#[test]
fn int_loop_body_interpolation_is_a_string() {
    let fixture = Fixture::new(INT_EXPORT, r#"plain = "${n}""#);
    for args in [&["validate"][..], &["plan"][..]] {
        let output = fixture.observe(args);
        assert!(output.status.success(), "{}", output_text(&output));
    }
}

#[test]
fn inferred_int_loop_body_keeps_current_consumer_behavior() {
    let fixture = Fixture::new("exports { names = [7] }\n", "plain = n");
    // carina#4655 changes inferred-export comparison at consumers. Today the
    // consumer has no static element type, so validate accepts this loop and
    // plan discovers the Int-to-String mismatch only after reading the export.
    let validation = fixture.observe(&["validate", "--json"]);
    assert!(validation.status.success(), "{}", output_text(&validation));
    let json: serde_json::Value =
        serde_json::from_slice(&validation.stdout).expect("validate JSON");
    assert_eq!(json["status"], "ok", "{json}");
    let plan = fixture.observe(&["plan"]);
    assert!(!plan.status.success(), "{}", output_text(&plan));
    let text = output_text(&plan);
    assert!(text.contains("resolved value constraint failed"), "{text}");
    assert!(text.contains("expected String, got Int"), "{text}");
}
