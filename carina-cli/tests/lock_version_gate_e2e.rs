#[path = "support/command_output.rs"]
mod command_output;

use std::fs;
use std::path::Path;
use std::process::Command;

use carina_core::hint::ProjectCommand;

fn carina_command(project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    command
        .current_dir(project)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("CARINA_MOCK_STATE_FILE", project.join("mock.json"))
        .env("CARINA_MOCK_OP_LOG", project.join("operations.log"));
    command
}

fn project_without_providers() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    for (file, source) in [
        (
            "backend.crn",
            "backend local { path = 'carina.state.json' }\n",
        ),
        ("exports.crn", "exports {\n  greeting: String = 'hi'\n}\n"),
    ] {
        fs::write(project.path().join(file), source).unwrap();
    }
    project
}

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
    let expected = format!(
        "uses format version 5, but this Carina reads only version 6. Carina v0.21.0 is the last release that reads format 5. Run `{init}` with Carina v0.21.0 to rewrite it as format 6, then upgrade. If the project declares no provider to install, v0.21.0 leaves the file unchanged. In that case, if the file contains nothing but its `version` line, delete it; `{init}` writes a new one once the project declares a provider to install. Otherwise keep its records: declare one provider temporarily, run `{init}` with Carina v0.21.0, then remove the declaration. The temporary provider's entry stays in the lock file."
    );
    for before in [
        "version = 5\n",
        "version = 5\n[[provider]]\nname = 'unused'\nsource = 'file://unused.wasm'\nmode = 'file'\nsha256 = 'abc'\n",
    ] {
        fs::write(&lock_path, before).unwrap();
        for command in ["init", "plan", "validate"] {
            let output = command_output::output(
                carina_command(project.path())
                    .arg(command)
                    .arg(project.path()),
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

#[test]
fn init_without_providers_rejects_invalid_locks_without_creating_artifacts() {
    for (before, expected_diagnostic) in [
        ("version = 5\n", "carina-providers.lock"),
        (
            "version = 5\n[[provider]]\nname = 'unused'\nsource = 'file://unused.wasm'\nmode = 'file'\nsha256 = 'abc'\n",
            "carina-providers.lock",
        ),
        (
            "version = 7\n",
            // The existing newer-version diagnostic omits the lock filename.
            "Lock file version 7 is newer than supported version 6. Please upgrade Carina.",
        ),
        ("version = [\n", "carina-providers.lock"),
    ] {
        for flag in [None, Some("--upgrade"), Some("--locked")] {
            let project = project_without_providers();
            let lock_path = project.path().join("carina-providers.lock");
            fs::write(&lock_path, before).unwrap();

            let validate =
                command_output::output(carina_command(project.path()).args(["validate", "."]));
            assert_eq!(
                validate.status.code(),
                Some(1),
                "{before:?}: {}{}",
                String::from_utf8_lossy(&validate.stdout),
                String::from_utf8_lossy(&validate.stderr)
            );
            assert!(
                String::from_utf8_lossy(&validate.stderr).contains(expected_diagnostic),
                "{before:?}: {}",
                String::from_utf8_lossy(&validate.stderr)
            );

            let output = command_output::output(
                carina_command(project.path())
                    .arg("init")
                    .args(flag)
                    .arg("."),
            );
            assert_eq!(
                output.status.code(),
                Some(1),
                "{flag:?}, {before:?}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stderr, validate.stderr, "{flag:?}, {before:?}");
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("Initialized successfully."),
                "{flag:?}, {before:?}"
            );
            assert_eq!(fs::read(&lock_path).unwrap(), before.as_bytes(), "{flag:?}");
            for artifact in ["carina-backend.lock", ".carina"] {
                assert!(
                    !project.path().join(artifact).exists(),
                    "{flag:?}, {before:?}: created {artifact}"
                );
            }
        }
    }
}

#[test]
fn init_without_providers_accepts_absent_and_current_locks_without_writing_them() {
    for before in [None, Some("version = 6\n")] {
        for flag in [None, Some("--upgrade"), Some("--locked")] {
            let project = project_without_providers();
            let lock_path = project.path().join("carina-providers.lock");
            if let Some(before) = before {
                fs::write(&lock_path, before).unwrap();
            }

            let output = command_output::output(
                carina_command(project.path())
                    .arg("init")
                    .args(flag)
                    .arg("."),
            );
            assert_eq!(
                output.status.code(),
                Some(0),
                "{flag:?}, {before:?}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("Initialized successfully."),
                "{flag:?}, {before:?}"
            );
            match before {
                Some(before) => {
                    assert_eq!(fs::read(&lock_path).unwrap(), before.as_bytes(), "{flag:?}");
                }
                None => assert!(!lock_path.exists(), "{flag:?}: created provider lock"),
            }
            assert!(
                !project.path().join(".carina").exists(),
                "{flag:?}, {before:?}: created .carina"
            );
        }
    }
}
