//! Process-level regressions for exports reading deferred-for children (carina#4892).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const GENERATED_STRINGS: &str = r#"["g1","g2"]"#;
const RESOURCES: &str = r#"let src = mock.test.deferred_source {
  name = "s1"
}
let rs = for (_, v) in src.generated_strings {
  mock.test.resource {
    name = v
  }
}
"#;

fn run(project: &Path, args: &[&str], generated_strings: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CARINA_MOCK_STATE_FILE")
        .env("CARINA_MOCK_GENERATED_STRINGS", generated_strings)
        .args(args)
        .output()
        .expect("run carina")
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn write_file(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create fixture directory");
    }
    fs::write(path, contents).expect("write fixture file");
}

fn initialize(project: &Path, export: &str) {
    write_file(
        project,
        "backend.crn",
        "backend local { path = 'carina.state.json' }\n",
    );
    write_file(project, "providers.crn", "provider mock {}\n");
    write_file(project, "main.crn", RESOURCES);
    write_file(
        project,
        "exports.crn",
        &format!("exports {{\n  x: String = {export}\n}}\n"),
    );
    let output = run(project, &["init", "."], GENERATED_STRINGS);
    assert!(
        output.status.success(),
        "init failed:\n{}",
        output_text(&output),
    );
}

fn read_state(project: &Path, text: &str) -> serde_json::Value {
    let contents = fs::read_to_string(project.join("carina.state.json"))
        .unwrap_or_else(|error| panic!("state must be written: {error}\n{text}"));
    serde_json::from_str(&contents)
        .unwrap_or_else(|error| panic!("invalid state JSON: {error}\n{text}"))
}

fn assert_export(project: &Path, output: &Output, expected: &str) -> serde_json::Value {
    let text = output_text(output);
    assert_eq!(output.status.code(), Some(0), "apply failed:\n{text}");
    let state = read_state(project, &text);
    assert_eq!(
        state["exports"],
        serde_json::json!({ "x": expected }),
        "exports must reflect the completed child write:\n{text}",
    );
    state
}

fn assert_no_changes(project: &Path, generated_strings: &str) {
    let plan = run(project, &["plan", "."], generated_strings);
    let text = output_text(&plan);
    assert!(plan.status.success(), "plan failed:\n{text}");
    assert!(
        text.contains("No changes"),
        "apply must converge on the first run:\n{text}",
    );
}

#[test]
fn apply_that_creates_deferred_children_writes_exports_reading_them() {
    let fixture = tempfile::tempdir().expect("tempdir");
    initialize(fixture.path(), "rs[0].identifier");

    let apply = run(
        fixture.path(),
        &["apply", ".", "--auto-approve"],
        GENERATED_STRINGS,
    );
    assert_export(fixture.path(), &apply, "g1-id");
    assert_no_changes(fixture.path(), GENERATED_STRINGS);
}

#[test]
fn apply_writes_interpolated_export_reading_a_deferred_child() {
    let fixture = tempfile::tempdir().expect("tempdir");
    initialize(fixture.path(), r#""id/${rs[0].identifier}""#);

    let apply = run(
        fixture.path(),
        &["apply", ".", "--auto-approve"],
        GENERATED_STRINGS,
    );
    assert_export(fixture.path(), &apply, "id/g1-id");
    assert_no_changes(fixture.path(), GENERATED_STRINGS);
}

#[test]
fn apply_that_recreates_deferred_children_writes_their_new_values() {
    let fixture = tempfile::tempdir().expect("tempdir");
    initialize(fixture.path(), "rs[0].identifier");

    let apply = run(
        fixture.path(),
        &["apply", ".", "--auto-approve"],
        GENERATED_STRINGS,
    );
    assert_export(fixture.path(), &apply, "g1-id");

    write_file(fixture.path(), "main.crn", &RESOURCES.replace("s1", "s2"));
    let generated_strings = r#"["h1","h2"]"#;
    let apply = run(
        fixture.path(),
        &["apply", ".", "--auto-approve"],
        generated_strings,
    );
    let state = assert_export(fixture.path(), &apply, "h1-id");
    let text = output_text(&apply);
    let child = state["resources"]
        .as_array()
        .and_then(|resources| {
            resources
                .iter()
                .find(|resource| resource["binding"] == "rs[0]")
        })
        .unwrap_or_else(|| panic!("rs[0] must be persisted:\n{text}"));
    assert_eq!(
        child["current"]["attributes"]["identifier"], "h1-id",
        "recreated child must have its new identifier:\n{text}",
    );
    assert_no_changes(fixture.path(), generated_strings);
}

#[test]
fn export_reading_a_missing_deferred_child_is_still_not_written() {
    let fixture = tempfile::tempdir().expect("tempdir");
    initialize(fixture.path(), "rs[5].identifier");

    let apply = run(
        fixture.path(),
        &["apply", ".", "--auto-approve"],
        GENERATED_STRINGS,
    );
    let text = output_text(&apply);
    assert_eq!(apply.status.code(), Some(1), "{text}");
    assert!(text.contains("export x not written"), "{text}");
    let state = read_state(fixture.path(), &text);
    assert!(state["exports"].get("x").is_none(), "{text}");
    for (binding, identifier) in [("rs[0]", "g1-id"), ("rs[1]", "g2-id")] {
        let child = state["resources"]
            .as_array()
            .and_then(|resources| {
                resources
                    .iter()
                    .find(|resource| resource["binding"] == binding)
            })
            .unwrap_or_else(|| panic!("{binding} must be persisted:\n{text}"));
        assert_eq!(
            child["current"]["attributes"]["identifier"], identifier,
            "successful child {binding} must be persisted:\n{text}",
        );
    }
}
