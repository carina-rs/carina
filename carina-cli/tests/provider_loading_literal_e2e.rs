//! Provider loading attributes obey the same literal-only rule in every CLI route.

#[path = "support/init_loading_project.rs"]
mod fixture;

use fixture::{Project, output_text};

fn assert_rejected_by_all_commands(files: &[(&str, &str)], attribute: &str) {
    let expected = format!("Provider 'mock': '{attribute}' must be a string literal");
    for command in ["init", "validate", "plan", "apply"] {
        let project = Project::new(files);
        let output = project.run(&[command, "."]);
        assert!(
            output.status.code().is_some_and(|code| code != 0),
            "{command} must reject a non-literal {attribute}: {}",
            output_text(&output),
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(&expected),
            "{command} must report {expected:?}: {}",
            output_text(&output),
        );
    }
}

#[test]
fn v2_version_variable_is_rejected_by_init_validate_plan_and_apply() {
    assert_rejected_by_all_commands(
        &[
            (
                "providers.crn",
                "let v = \"0.1.0\"\nprovider mock {\n  version = v\n}\n",
            ),
            ("backend.crn", "backend local { path = \"state.json\" }\n"),
        ],
        "version",
    );
}

#[test]
fn r1_revision_variable_is_rejected_by_init_validate_plan_and_apply() {
    assert_rejected_by_all_commands(
        &[
            (
                "providers.crn",
                "let r = \"abc123\"\nprovider mock {\n  revision = r\n}\n",
            ),
            ("backend.crn", "backend local { path = \"state.json\" }\n"),
        ],
        "revision",
    );
}

// guard: unchanged by case C
#[test]
fn sibling_version_variable_is_rejected_by_init_validate_plan_and_apply() {
    assert_rejected_by_all_commands(
        &[
            ("providers.crn", "provider mock {\n  version = v\n}\n"),
            ("vars.crn", "let v = \"0.1.0\"\n"),
            ("backend.crn", "backend local { path = \"state.json\" }\n"),
        ],
        "version",
    );
}

// guard: unchanged by case C
#[test]
fn literal_version_still_succeeds_for_init_and_validate() {
    let project = Project::new(&[
        ("providers.crn", "provider mock { version = \"0.1.0\" }\n"),
        ("backend.crn", "backend local { path = \"state.json\" }\n"),
    ]);
    for command in ["init", "validate"] {
        let output = project.run(&[command, "."]);
        assert!(
            output.status.success(),
            "{command} must accept a literal version: {}",
            output_text(&output),
        );
    }
}
