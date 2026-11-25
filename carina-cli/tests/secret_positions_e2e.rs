//! Executable form of the #4589 case table confirmed 2026-11-22; reject rows fail until the position rule lands.

#[path = "support/secret_positions.rs"]
mod fixtures;

use std::process::Command;

use fixtures::{Fixture, SECRET_TOKEN, resource, source};

fn assert_validate(fixture: Fixture, accepts: bool) {
    let home = fixture.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    // Inherited mock controls must not change a row or write outside its fixture.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("CARINA_MOCK_") {
            command.env_remove(name);
        }
    }
    let output = command
        .current_dir(fixture.path())
        .arg("validate")
        .arg(fixture.path())
        .env("HOME", &home)
        .env("CARINA_TEST_HOME", &home)
        .env("CARINA_TRUST_RECORD_DIR", home.join(".carina/trust"))
        .env("CARINA_PLUGIN_CACHE_DIR", home.join(".carina/plugin-cache"))
        .env("CARINA_MOCK_STATE_FILE", home.join("mock-state.json"))
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .output()
        .expect("run the real carina validate binary");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !text
            .to_ascii_lowercase()
            .contains(&SECRET_TOKEN.to_ascii_lowercase()),
        "CLI output disclosed the secret token (case-insensitive)"
    );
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
