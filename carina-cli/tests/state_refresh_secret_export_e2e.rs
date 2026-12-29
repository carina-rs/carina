use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const SECRET_TOKEN: &str = "PXold9";
const VALUE_CHECK_MESSAGE: &str =
    "secret-reference: a protected value cannot be used in a public expression";
const DEFERRED_RESOURCES: &str = r#"let src = mock.test.deferred_source {
  name = "s1"
}
let rs = for (_, v) in src.generated_strings {
  mock.test.resource {
    name = v
    comment = secret("PXold9")
  }
}
"#;
const IF_RESOURCE: &str = r#"let rs = if true {
  mock.test.resource {
    name = "r"
    comment = secret("PXold9")
    tags = { k = secret("PXold9") p = "public" }
  }
}
"#;

fn run(project: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_carina"))
        .current_dir(project)
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR_FORCE")
        .env_remove("CARINA_MOCK_STATE_FILE")
        .env("CARINA_MOCK_GENERATED_STRINGS", r#"["g1","g2"]"#)
        .args(args)
        .output()
        .expect("run carina")
}

fn output_text(output: &Output) -> String {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        !text.contains(SECRET_TOKEN),
        "command output disclosed the secret token"
    );
    text
}

fn write_file(project: &Path, name: &str, contents: &str) {
    fs::write(project.join(name), contents).expect("write fixture file");
}

fn apply_without_exports(resources: &str, export: &str) -> tempfile::TempDir {
    let fixture = tempfile::tempdir().expect("tempdir");
    let project = fixture.path();
    write_file(
        project,
        "backend.crn",
        "backend local { path = 'carina.state.json' }\n",
    );
    write_file(project, "providers.crn", "provider mock {}\n");
    write_file(project, "main.crn", resources);
    for args in [&["init", "."][..], &["apply", ".", "--auto-approve"][..]] {
        let output = run(project, args);
        let text = output_text(&output);
        assert_eq!(output.status.code(), Some(0), "{args:?} failed:\n{text}");
    }
    write_file(
        project,
        "exports.crn",
        &format!("exports {{\n  x: String = {export}\n}}\n"),
    );
    fixture
}

fn read_state(project: &Path) -> serde_json::Value {
    let contents = fs::read_to_string(project.join("carina.state.json")).expect("read state");
    assert!(
        !contents.contains(SECRET_TOKEN),
        "state file disclosed the secret token"
    );
    serde_json::from_str(&contents).expect("valid state JSON")
}

fn assert_refresh_rejected(project: &Path, expected_message: &str) {
    let output = run(project, &["state", "refresh", "."]);
    let text = output_text(&output);
    let state = read_state(project);
    assert!(
        state["exports"].get("x").is_none(),
        "rejected export must not be persisted"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "refresh must reject:\n{text}"
    );
    assert!(text.contains(expected_message), "{text}");
}

fn assert_refresh_export(project: &Path, expected: &str) {
    let output = run(project, &["state", "refresh", "."]);
    let text = output_text(&output);
    let state = read_state(project);
    assert_eq!(output.status.code(), Some(0), "refresh failed:\n{text}");
    assert_eq!(state["exports"], serde_json::json!({ "x": expected }));
}

#[test]
fn refresh_rejects_deferred_for_child_secret_export() {
    let fixture = apply_without_exports(DEFERRED_RESOURCES, "rs[0].comment");
    assert_refresh_rejected(
        fixture.path(),
        carina_core::validation::secret_uses::SecretUseCode::SecretReference.message(),
    );
}

#[test]
fn refresh_rejects_known_count_for_child_secret_export() {
    let fixture = apply_without_exports(
        r#"let rs = for (_, v) in ["a", "b"] {
  mock.test.resource { name = v comment = secret("PXold9") }
}
"#,
        "rs[0].comment",
    );
    assert_refresh_rejected(
        fixture.path(),
        carina_core::validation::secret_uses::SecretUseCode::SecretReference.message(),
    );
}

#[test]
fn refresh_rejects_if_bound_secret_export() {
    let fixture = apply_without_exports(IF_RESOURCE, "rs.comment");
    assert_refresh_rejected(fixture.path(), VALUE_CHECK_MESSAGE);
}

#[test]
fn refresh_rejects_interpolated_if_bound_secret_export() {
    let fixture = apply_without_exports(IF_RESOURCE, r#""p-${rs.comment}""#);
    assert_refresh_rejected(fixture.path(), VALUE_CHECK_MESSAGE);
}

#[test]
fn refresh_rejects_if_bound_secret_map_leaf_export() {
    let fixture = apply_without_exports(IF_RESOURCE, r#"rs.tags["k"]"#);
    assert_refresh_rejected(fixture.path(), VALUE_CHECK_MESSAGE);
}

#[test]
fn refresh_rejects_if_bound_newly_secret_export() {
    let fixture = tempfile::tempdir().expect("tempdir");
    let project = fixture.path();
    write_file(
        project,
        "backend.crn",
        "backend local { path = 'carina.state.json' }\n",
    );
    write_file(project, "providers.crn", "provider mock {}\n");
    write_file(
        project,
        "main.crn",
        &IF_RESOURCE.replace(r#"comment = secret("PXold9")"#, r#"comment = "PXold9""#),
    );
    // The applied comment was public, so output and state may still contain it.
    for args in [&["init", "."][..], &["apply", ".", "--auto-approve"][..]] {
        let output = run(project, args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?} failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    write_file(project, "main.crn", IF_RESOURCE);
    write_file(
        project,
        "exports.crn",
        "exports { x: String = rs.comment }\n",
    );

    let output = run(project, &["state", "refresh", "."]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "refresh must reject:\n{text}"
    );
    assert!(text.contains(VALUE_CHECK_MESSAGE), "{text}");
    let contents = fs::read_to_string(project.join("carina.state.json")).expect("read state");
    let state: serde_json::Value = serde_json::from_str(&contents).expect("valid state JSON");
    assert!(
        state["exports"].get("x").is_none(),
        "rejected export must not be persisted"
    );
}

#[test]
fn refresh_exports_if_bound_public_name() {
    let fixture = apply_without_exports(IF_RESOURCE, "rs.name");
    assert_refresh_export(fixture.path(), "r");
}

#[test]
fn refresh_exports_if_bound_public_map_sibling() {
    let fixture = apply_without_exports(IF_RESOURCE, r#"rs.tags["p"]"#);
    assert_refresh_export(fixture.path(), "public");
}

#[test]
fn repeated_refresh_rejects_if_bound_secret_export() {
    let fixture = apply_without_exports(IF_RESOURCE, "rs.comment");
    assert_refresh_rejected(fixture.path(), VALUE_CHECK_MESSAGE);
    assert_refresh_rejected(fixture.path(), VALUE_CHECK_MESSAGE);
}
