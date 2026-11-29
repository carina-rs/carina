//! Executable form of the #4589 authored-position and reference case table.

#[path = "support/secret_positions.rs"]
mod fixtures;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use carina_core::validation::secret_uses::SecretUseCode;
use fixtures::{Fixture, SECRET_TOKEN, TYPE_LAYER_MESSAGE, resource, source};

fn run(fixture: &Fixture, args: &[&str]) -> Output {
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    // Inherited mock controls must not change a row or write outside its fixture.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CARINA_MOCK_") {
            command.env_remove(name);
        }
    }
    command
        .current_dir(fixture.path())
        .args(args)
        .env("HOME", &home)
        .env("CARINA_TEST_HOME", &home)
        .env("CARINA_TRUST_RECORD_DIR", home.join(".carina/trust"))
        .env("CARINA_PLUGIN_CACHE_DIR", home.join(".carina/plugin-cache"))
        .env("CARINA_MOCK_STATE_FILE", home.join("mock-state.json"))
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .expect("run the real carina binary")
}

fn assert_redacted(bytes: &[u8]) {
    assert!(
        !bytes
            .windows(SECRET_TOKEN.len())
            .any(|window| window.eq_ignore_ascii_case(SECRET_TOKEN.as_bytes())),
        "CLI output or generated file disclosed the secret token (case-insensitive)"
    );
}

fn output_text(output: &Output) -> String {
    assert_redacted(&output.stdout);
    assert_redacted(&output.stderr);
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_generated_files_redacted(directory: &Path, inputs: &BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            assert_generated_files_redacted(&path, inputs);
        } else {
            let bytes = std::fs::read(&path).unwrap();
            // Unchanged authored fixtures deliberately contain the secret token.
            if inputs.get(&path) != Some(&bytes) {
                assert_redacted(&bytes);
            }
        }
    }
}

fn assert_rejected_at_plan(fixture: &Fixture) {
    let inputs = fixture
        .files
        .iter()
        .map(|path| (path.clone(), std::fs::read(path).unwrap()))
        .collect();
    let init = run(fixture, &["init", "."]);
    let text = output_text(&init);
    // Include state, plan, locks and the isolated home's mock-state.json, if written.
    assert_generated_files_redacted(fixture.path(), &inputs);
    assert!(init.status.success(), "init must succeed: {text}");

    let plan = run(fixture, &["plan", "--out", "plan.json", "."]);
    let text = output_text(&plan);
    assert_generated_files_redacted(fixture.path(), &inputs);
    assert!(
        plan.status.code().is_some_and(|code| code != 0),
        "plan must reject this row with a non-zero exit code: {text}"
    );
    assert!(
        text.contains(TYPE_LAYER_MESSAGE),
        "plan must report the type-layer rejection: {text}"
    );
}

fn assert_validate(fixture: Fixture, accepts: bool) {
    let expected = fixture.expectation(accepts);
    let output = run(&fixture, &["validate", "."]);
    let text = output_text(&output);
    if !accepts {
        assert!(
            text.contains(expected.message()),
            "validate must report {expected:?}: {text}"
        );
    }
    if accepts {
        assert!(
            output.status.success(),
            "validate must accept this row: {text}"
        );
    } else {
        assert!(
            output.status.code().is_some_and(|code| code != 0),
            "validate must reject this row with a non-zero exit code: {text}"
        );
    }
    if fixture.reject_at_plan {
        assert!(accepts, "plan-only rejection rows must pass validate");
        assert_rejected_at_plan(&fixture);
    }
}

macro_rules! case {
    ($name:ident, $accepts:literal, $fixture:expr) => {
        #[test]
        fn $name() {
            assert_validate($fixture, $accepts);
        }
    };
}

// Decrypt rows intentionally never enter this binary suite: its decryptor is KMS.
fixtures::secret_position_cases!(case);
