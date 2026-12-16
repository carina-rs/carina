//! Process-level regressions for exports after dependent writes (carina#4704).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CARINA_MOCK_STATE_FILE")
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

fn initialize(project: &Path) {
    let output = run(project, &["init", "."]);
    assert!(
        output.status.success(),
        "init failed:\n{}",
        output_text(&output),
    );
}

#[test]
fn live_apply_updates_dependent_export_after_replace() {
    const RESOURCES: &str = r#"let r = mock.test.resource {
  name = "alpha"
}
let d = mock.test.resource {
  name = "d"
  comment = r.identifier
}
"#;
    const EXPORTS: &str = r#"exports {
  dc: String = d.comment
  rc: String = r.identifier
}
"#;

    let fixture = tempfile::tempdir().expect("tempdir");
    write_file(
        fixture.path(),
        "backend.crn",
        "backend local { path = 'carina.state.json' }\nprovider mock {}\n",
    );
    write_file(fixture.path(), "main.crn", RESOURCES);
    write_file(fixture.path(), "exports.crn", EXPORTS);
    initialize(fixture.path());

    let apply = run(
        fixture.path(),
        &["apply", ".", "--auto-approve", "--lock=false"],
    );
    assert!(
        apply.status.success(),
        "initial apply failed:\n{}",
        output_text(&apply),
    );

    write_file(
        fixture.path(),
        "main.crn",
        &RESOURCES.replace("alpha", "beta"),
    );
    let apply = run(
        fixture.path(),
        &["apply", ".", "--auto-approve", "--lock=false"],
    );
    assert!(
        apply.status.success(),
        "replacing apply failed:\n{}",
        output_text(&apply),
    );

    let state: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(fixture.path().join("carina.state.json"))
            .expect("state must be written"),
    )
    .expect("valid state JSON");
    let resources = state["resources"].as_array().expect("state resources");
    let dependent = resources
        .iter()
        .find(|resource| resource["binding"] == "d")
        .expect("dependent resource must be written");
    assert_eq!(dependent["current"]["attributes"]["comment"], "beta-id");
    let replaced = resources
        .iter()
        .find(|resource| resource["binding"] == "r")
        .expect("replaced resource must be written");
    assert_eq!(replaced["current"]["attributes"]["identifier"], "beta-id");

    assert_eq!(
        state["exports"],
        serde_json::json!({ "dc": "beta-id", "rc": "beta-id" }),
        "exports must reflect the completed dependent write",
    );

    let replan = run(fixture.path(), &["plan", "."]);
    let replan_text = output_text(&replan);
    assert!(replan.status.success(), "replan failed:\n{replan_text}");
    assert!(
        replan_text.contains("No changes"),
        "persisted exports must compare equal on re-plan:\n{replan_text}",
    );
}
