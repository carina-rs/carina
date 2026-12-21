#[path = "support/command_output.rs"]
mod command_output;

use std::fs;
use std::process::Command;

use carina_core::hint::ProjectCommand;

#[test]
fn init_plan_and_validate_reject_format5_locks_without_rewriting() {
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
    let init = ProjectCommand::new("init", project.path()).to_string();
    let prefix = "uses format version 5, but this Carina reads only version 6. Carina v0.21.0 is the last release that reads format 5.";
    for (before, recovery) in [
        (
            "version = 5\n",
            format!(
                "This lock has no provider entries. If the project declares no providers to install, `{init}` with Carina v0.21.0 does not rewrite it; a lock with no provider entries can be deleted, and `{init}` re-creates it."
            ),
        ),
        (
            "version = 5\n[[provider]]\nname = 'unused'\nsource = 'file://unused.wasm'\nmode = 'file'\nsha256 = 'abc'\n",
            format!(
                "Run `{init}` with Carina v0.21.0 to rewrite the lock as format 6; it does so when the project declares at least one provider to install (pins and egress consent are carried over)."
            ),
        ),
    ] {
        fs::write(&lock_path, before).unwrap();
        let expected = format!("{prefix} {recovery}");
        for command in ["init", "plan", "validate"] {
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
            assert_eq!(
                fs::read(&lock_path).unwrap(),
                before.as_bytes(),
                "{command}"
            );
        }
    }
}
