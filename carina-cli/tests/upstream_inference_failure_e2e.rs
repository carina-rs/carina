//! An invalid upstream export must reject every consumer route (carina#4636).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const VALID_UPSTREAM: &str = "exports { x = [\"a\"] }\n";
const INVALID_UPSTREAM: &str = "exports {\n  x = [\"a\", 1]\n}\n";
const INFERENCE_ERROR: &str =
    "export 'x': type annotation required: collection element types disagree: `String` vs `Int`";

fn run_cli(directory: &Path, arguments: &[&str]) -> Output {
    // nextest supplies an isolated HOME; both backends stay in this fixture.
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(directory)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "warn")
        .env_remove("CLICOLOR_FORCE")
        .args(arguments)
        .output()
        .expect("run carina")
}

fn describe(output: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_success(output: &Output, operation: &str) {
    assert!(
        output.status.success(),
        "carina {operation} failed\n{}",
        describe(output),
    );
}

fn write_project(directory: &Path, main: &str) {
    fs::create_dir(directory).expect("create project directory");
    fs::write(directory.join("main.crn"), main).expect("write main configuration");
    fs::write(directory.join("providers.crn"), "provider mock {}\n")
        .expect("write provider configuration");
    fs::write(
        directory.join("backend.crn"),
        "backend local { path = \"carina.state.json\" }\n",
    )
    .expect("write backend configuration");
}

fn downstream_source(uses_export: bool) -> String {
    let attribute = if uses_export {
        "list = up.x"
    } else {
        "plain = \"z\""
    };
    format!(
        "let up = upstream_state {{ source = \"../up\" }}\nmock.example.consumer {{ {attribute} }}\n"
    )
}

fn assert_upstream_rejects(upstream: &Path, diagnostic: &str) {
    let output = run_cli(upstream, &["validate", "."]);
    assert!(
        !output.status.success(),
        "the upstream itself must reject the fixture\n{}",
        describe(&output),
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(diagnostic),
        "the upstream must reject the intended export error\n{}",
        describe(&output),
    );
    eprintln!(
        "upstream validate (expected rejection):\n{}",
        describe(&output)
    );
}

fn assert_upstream_source_error(
    output: &Output,
    operation: &str,
    diagnostic: &str,
    upstream_location: &str,
    json: bool,
) {
    assert!(
        !output.status.success(),
        "carina {operation} must reject the invalid upstream source\n{}",
        describe(output),
    );
    let messages = if json {
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("invalid validate JSON: {error}\n{}", describe(output)));
        assert_eq!(report["status"], "error", "{report:#}");
        report["errors"]
            .as_array()
            .expect("validate JSON errors")
            .iter()
            .map(|error| error["message"].as_str().expect("diagnostic message"))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    for expected in [
        "upstream_state `up`",
        "source `../up`",
        upstream_location,
        diagnostic,
    ] {
        assert!(
            messages.contains(expected),
            "carina {operation} must carry {expected:?} in its upstream error\n{}",
            describe(output),
        );
    }
    assert_eq!(
        messages.matches(diagnostic).count(),
        1,
        "carina {operation} must render the upstream diagnostic once\n{}",
        describe(output),
    );
}

#[derive(Clone, Copy)]
enum Route {
    Validate,
    ValidateJson,
    Plan,
    SavedApply,
    LiveApply,
}

impl Route {
    fn arguments(self) -> &'static [&'static str] {
        match self {
            Self::Validate => &["validate", "."],
            Self::ValidateJson => &["validate", "--json", "."],
            Self::Plan => &["plan", "."],
            Self::SavedApply => &["plan", "--out", "saved.plan", "."],
            Self::LiveApply => &["apply", "--auto-approve", "."],
        }
    }
}

fn rejects_failed_export_inference(route: Route, uses_export: bool) {
    let root = tempfile::tempdir().expect("create fixture root");
    let upstream = root.path().join("up");
    let downstream = root.path().join("down");
    write_project(&upstream, VALID_UPSTREAM);
    write_project(&downstream, &downstream_source(uses_export));

    if matches!(route, Route::Plan | Route::SavedApply | Route::LiveApply) {
        assert_success(&run_cli(&upstream, &["init", "."]), "init upstream");
        assert_success(
            &run_cli(&upstream, &["apply", "--auto-approve", "."]),
            "apply valid upstream",
        );
        let state: serde_json::Value = serde_json::from_slice(
            &fs::read(upstream.join("carina.state.json")).expect("read upstream state"),
        )
        .expect("decode upstream state");
        assert_eq!(state["exports"]["x"], serde_json::json!(["a"]));
        assert_success(&run_cli(&downstream, &["init", "."]), "init downstream");
    }

    // Keep the valid persisted value while invalidating the upstream source.
    fs::write(upstream.join("main.crn"), INVALID_UPSTREAM).expect("invalidate upstream source");
    assert_upstream_rejects(&upstream, INFERENCE_ERROR);

    let arguments = route.arguments();
    let output = run_cli(&downstream, arguments);
    if matches!(route, Route::SavedApply) && output.status.success() {
        // Record the complete broken saved-plan route before failing at plan.
        let apply = run_cli(&downstream, &["apply", "--auto-approve", "saved.plan"]);
        eprintln!(
            "saved apply after unexpected plan success:\n{}",
            describe(&apply)
        );
    }
    assert_upstream_source_error(
        &output,
        &arguments.join(" "),
        INFERENCE_ERROR,
        "../up/main.crn:2:3:",
        matches!(route, Route::ValidateJson),
    );
    if matches!(route, Route::SavedApply) {
        assert!(
            !downstream.join("saved.plan").exists(),
            "a rejected upstream must not produce an applicable saved plan",
        );
    }
}

macro_rules! rejects_inference_failure {
    ($name:ident, $route:ident, $uses_export:literal) => {
        #[test]
        fn $name() {
            rejects_failed_export_inference(Route::$route, $uses_export);
        }
    };
}

rejects_inference_failure!(validate_rejects_used_failed_export, Validate, true);
rejects_inference_failure!(validate_rejects_unused_failed_export, Validate, false);
rejects_inference_failure!(validate_json_rejects_used_failed_export, ValidateJson, true);
rejects_inference_failure!(
    validate_json_rejects_unused_failed_export,
    ValidateJson,
    false
);
rejects_inference_failure!(plan_rejects_used_failed_export, Plan, true);
rejects_inference_failure!(plan_rejects_unused_failed_export, Plan, false);
rejects_inference_failure!(
    saved_apply_rejects_used_failed_export_at_plan,
    SavedApply,
    true
);
rejects_inference_failure!(
    saved_apply_rejects_unused_failed_export_at_plan,
    SavedApply,
    false
);
rejects_inference_failure!(live_apply_rejects_used_failed_export, LiveApply, true);
rejects_inference_failure!(live_apply_rejects_unused_failed_export, LiveApply, false);

#[test]
fn saved_apply_rejects_export_inference_broken_after_plan() {
    let root = tempfile::tempdir().expect("create fixture root");
    let upstream = root.path().join("up");
    let downstream = root.path().join("down");
    write_project(&upstream, VALID_UPSTREAM);
    write_project(&downstream, &downstream_source(true));
    assert_success(&run_cli(&upstream, &["init", "."]), "init upstream");
    assert_success(
        &run_cli(&upstream, &["apply", "--auto-approve", "."]),
        "apply valid upstream",
    );
    assert_success(&run_cli(&downstream, &["init", "."]), "init downstream");
    assert_success(
        &run_cli(&downstream, &["plan", "--out", "saved.plan", "."]),
        "save plan while upstream is valid",
    );
    assert!(downstream.join("saved.plan").is_file());

    fs::write(upstream.join("main.crn"), INVALID_UPSTREAM).expect("invalidate upstream source");
    assert_upstream_rejects(&upstream, INFERENCE_ERROR);

    let output = run_cli(&downstream, &["apply", "--auto-approve", "saved.plan"]);
    assert_upstream_source_error(
        &output,
        "apply saved.plan after invalidating upstream",
        INFERENCE_ERROR,
        "../up/main.crn:2:3:",
        false,
    );
    assert_eq!(
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        )
        .matches(INFERENCE_ERROR)
        .count(),
        1,
        "saved apply must render the diagnostic exactly once across both streams\n{}",
        describe(&output),
    );
}

#[test]
#[ignore = "k09: discovery exports Known(String); public-value/secret-use validation fails separately from export inference (carina#4676)"]
fn k09_secret_reference_is_reported_as_upstream_source_error() {
    let root = tempfile::tempdir().expect("create fixture root");
    let upstream = root.path().join("up");
    let downstream = root.path().join("down");
    write_project(
        &upstream,
        "let r = mock.test.resource { name = \"u\" password = secret(\"p\") }\nexports { x = r.password }\n",
    );
    write_project(
        &downstream,
        "let up = upstream_state { source = \"../up\" }\nmock.example.consumer { plain = up.x }\n",
    );
    let diagnostic = "secret-reference: a protected value cannot be used in a public expression";
    assert_upstream_rejects(&upstream, diagnostic);

    assert_upstream_source_error(
        &run_cli(&downstream, &["validate", "."]),
        "validate . (k09)",
        diagnostic,
        "../up/main.crn:2:15:",
        false,
    );
}
