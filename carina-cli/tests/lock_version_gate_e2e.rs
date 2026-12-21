#[path = "support/command_output.rs"]
mod command_output;

use std::fs;
use std::process::Command;

use carina_core::hint::ProjectCommand;

#[test]
fn init_and_plan_reject_format5_lock_without_rewriting() {
    let project = tempfile::tempdir().unwrap();
    for (file, source) in [
        (
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        ),
        ("providers.crn", "provider mock {}\n"),
        ("main.crn", "mock.test.resource { name = 'example' }\n"),
    ] {
        fs::write(project.path().join(file), source).unwrap();
    }
    let lock_path = project.path().join("carina-providers.lock");
    let before = b"version = 5\n";
    fs::write(&lock_path, before).unwrap();
    let init = ProjectCommand::new("init", project.path()).to_string();
    let expected = format!(
        "uses format version 5, but this Carina reads only version 6. Carina v0.21.0 is the last release that reads format 5. This lock has no provider entries. If the project declares no providers to install, `{init}` with Carina v0.21.0 does not rewrite it; a lock with no provider entries can be deleted, and `{init}` re-creates it."
    );
    for command in ["init", "plan"] {
        let output = command_output::output(
            Command::new(env!("CARGO_BIN_EXE_carina"))
                .arg(command)
                .arg(project.path())
                .env("NO_COLOR", "1")
                .env_remove("CLICOLOR_FORCE")
                .env("CARINA_MOCK_STATE_FILE", project.path().join("mock.json"))
                .env("CARINA_MOCK_OP_LOG", project.path().join("operations.log")),
        );
        assert!(
            !output.status.success(),
            "{command}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(&expected), "{command}: {stderr}");
        assert_eq!(fs::read(&lock_path).unwrap(), before, "{command}");
    }
}
