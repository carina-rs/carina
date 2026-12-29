#![cfg(unix)]

use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use carina_core::hint::ProjectCommand;
use tempfile::TempDir;

type OutputReaders = (JoinHandle<Vec<u8>>, JoinHandle<Vec<u8>>);

// These permission-based reproductions require an unprivileged Unix user:
// root can still create and remove files in a directory with mode 0555.
// The fixture owns both cleanup guards so a panic kills the child before
// restoring state/ to 0755 and allowing TempDir to remove the project.
struct LockReleaseProject {
    temp: TempDir,
    child: Option<Child>,
    readers: Option<OutputReaders>,
}

impl LockReleaseProject {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create temporary project");
        let root = temp.path();
        fs::create_dir(root.join("state")).unwrap();
        fs::write(
            root.join("main.crn"),
            "let tracked = mock.test.resource { name = \"tracked\" }\n",
        )
        .unwrap();
        fs::write(root.join("providers.crn"), "provider mock {}\n").unwrap();
        fs::write(
            root.join("backend.crn"),
            "backend local { path = \"state/carina.state.json\" }\n",
        )
        .unwrap();
        let mut project = Self {
            temp,
            child: None,
            readers: None,
        };
        assert_success(&project.run(&["init"]));
        project
    }

    fn root(&self) -> &Path {
        self.temp.path()
    }

    fn state_path(&self) -> PathBuf {
        self.root().join("state/carina.state.json")
    }

    fn lock_path(&self) -> PathBuf {
        self.state_path().with_extension("lock")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
        command
            .args(args)
            .arg(self.root())
            .current_dir(self.root())
            .env("PWD", self.root())
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env(
                "CARINA_MOCK_STATE_FILE",
                self.root().join("mock-provider-state.json"),
            );
        command
    }

    fn spawn(&mut self, mut command: Command) -> Receiver<()> {
        assert!(self.child.is_none() && self.readers.is_none());
        self.child = Some(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn carina"),
        );
        let child = self.child.as_mut().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (prompt_tx, prompt_rx) = mpsc::channel();
        self.readers = Some((
            thread::spawn(move || {
                let mut captured = Vec::new();
                // The prompt has no trailing newline; read bytes, not lines.
                for byte in BufReader::new(stdout).bytes() {
                    captured.push(byte.expect("read child stdout"));
                    if captured.ends_with(b"Enter a value: ") {
                        let _ = prompt_tx.send(());
                    }
                }
                captured
            }),
            thread::spawn(move || {
                let mut captured = Vec::new();
                stderr
                    .read_to_end(&mut captured)
                    .expect("read child stderr");
                captured
            }),
        ));
        prompt_rx
    }

    fn answer(&mut self, answer: &[u8]) {
        let mut stdin = self.child.as_mut().unwrap().stdin.take().unwrap();
        stdin.write_all(answer).expect("answer confirmation prompt");
    }

    fn wait(&mut self) -> Output {
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                break status;
            }
            // wall-clock-ok: hang guard for a real binary; Drop kills and reaps a stuck child.
            assert!(Instant::now() < deadline, "carina did not exit");
            thread::sleep(Duration::from_millis(10));
        };
        self.child.take();
        let (stdout, stderr) = self.readers.take().unwrap();
        Output {
            status,
            stdout: stdout.join().expect("join stdout reader"),
            stderr: stderr.join().expect("join stderr reader"),
        }
    }

    fn run(&mut self, args: &[&str]) -> Output {
        let command = self.command(args);
        let _ = self.spawn(command);
        self.wait()
    }

    fn wait_for_lock(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // Acquisition creates the file before its JSON is fully written.
            if let Ok(content) = fs::read_to_string(self.lock_path())
                && let Ok(lock) = serde_json::from_str::<serde_json::Value>(&content)
                && let Some(id) = lock.get("id").and_then(serde_json::Value::as_str)
            {
                return id.to_owned();
            }
            // wall-clock-ok: hang guard for the real binary to finish writing its acquired lock.
            assert!(Instant::now() < deadline, "carina did not acquire its lock");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn deny_state_writes(&self) {
        fs::set_permissions(self.root().join("state"), fs::Permissions::from_mode(0o555))
            .expect("make state directory read-only");
    }

    fn restore_state_writes(&self) {
        fs::set_permissions(self.root().join("state"), fs::Permissions::from_mode(0o755))
            .expect("restore state directory permissions");
    }

    fn seed_unknown_state(&self) {
        fs::write(
            self.state_path(),
            serde_json::to_vec_pretty(&serde_json::json!({
                "version": carina_state::StateFile::CURRENT_VERSION,
                "exports_version": carina_state::PublishedExports::CURRENT_VERSION,
                "serial": 1,
                "lineage": "lock-release-failure-e2e",
                "carina_version": "test",
                "resources": [{
                    "resource_type": "test.resource",
                    "identity": "tracked",
                    "provider": "mock",
                    "current": {
                        "kind": "create_outcome_unknown",
                        "started_at": "2026-10-30T03:00:00Z"
                    }
                }],
                "exports": {}
            }))
            .unwrap(),
        )
        .unwrap();
    }
}

impl Drop for LockReleaseProject {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::set_permissions(self.root().join("state"), fs::Permissions::from_mode(0o755));
    }
}

fn wait_for_prompt(prompt: Receiver<()>) {
    // wall-clock-ok: hang guard for the unterminated confirmation prompt from a real binary.
    prompt
        .recv_timeout(Duration::from_secs(10))
        .expect("carina did not reach its confirmation prompt");
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "{output:#?}");
}

fn release_error() -> String {
    format!(
        "I/O error: Failed to remove lock file: {}",
        io::Error::from_raw_os_error(libc::EACCES)
    )
}

fn assert_release_warning(project: &LockReleaseProject, output: &Output, lock_id: &str) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let force_unlock = ProjectCommand::new("force-unlock", project.root())
        .with_argument(lock_id)
        .to_string();
    let warning = format!(
        "warning: failed to release the state lock: {}\n\
         The state lock may still be held. If no other run is using this state, run: `{force_unlock}`\n",
        release_error()
    );
    assert!(
        stderr.contains(&warning),
        "expected {warning:?}\n{output:#?}"
    );
    assert_eq!(
        stderr
            .matches("warning: failed to release the state lock:")
            .count(),
        1,
        "{output:#?}"
    );
    assert!(!stdout.contains("Lock released"), "{output:#?}");
    assert!(
        project.lock_path().exists(),
        "failed release must leave the lock file"
    );
    force_unlock
}

fn assert_save_error(output: &Output) {
    assert_eq!(output.status.code(), Some(1), "{output:#?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Saving normally renews the lock before replacing state. Mode 0555 can
    // fail that precondition as well as the atomic state-file replacement.
    assert!(
        stderr.lines().any(|line| {
            line.starts_with("Error:")
                && (line.contains("Failed to renew lock file:")
                    || line.contains("Failed to replace state file:"))
        }),
        "the operation's state-save error must remain the returned error\n{output:#?}"
    );
    assert!(
        !stderr
            .lines()
            .any(|line| line.starts_with("Error:") && line.contains("Failed to remove lock file:")),
        "the release failure must not replace the operation's error\n{output:#?}"
    );
}

#[test]
fn apply_save_and_release_failures_warn_and_allow_force_unlock() {
    let mut project = LockReleaseProject::new();
    let prompt = project.spawn(project.command(&["apply"]));
    wait_for_prompt(prompt);
    let lock_id = project.wait_for_lock();
    project.deny_state_writes();
    project.answer(b"yes\n");
    let output = project.wait();

    assert_save_error(&output);
    let force_unlock = assert_release_warning(&project, &output, &lock_id);

    project.restore_state_writes();
    // Execute the advertised shell-quoted command using this test's binary.
    let mut recovery = Command::new("/bin/sh");
    recovery
        .current_dir(project.root())
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .args([
            "-c",
            &format!(
                "exec \"$1\" {}",
                force_unlock.strip_prefix("carina ").unwrap()
            ),
            "lock-release-recovery",
            env!("CARGO_BIN_EXE_carina"),
        ]);
    let _ = project.spawn(recovery);
    assert_success(&project.wait());
    assert!(
        !project.lock_path().exists(),
        "force-unlock must remove the lock"
    );
}

#[test]
fn destroy_save_and_release_failures_warn() {
    let mut project = LockReleaseProject::new();
    assert_success(&project.run(&["apply", "--auto-approve"]));
    let prompt = project.spawn(project.command(&["destroy", "--refresh=false"]));
    wait_for_prompt(prompt);
    let lock_id = project.wait_for_lock();
    project.deny_state_writes();
    project.answer(b"yes\n");
    let output = project.wait();

    assert_save_error(&output);
    assert_release_warning(&project, &output, &lock_id);
}

#[test]
fn state_forget_save_and_release_failures_warn() {
    let mut project = LockReleaseProject::new();
    project.seed_unknown_state();
    let prompt =
        project.spawn(project.command(&["state", "forget", "mock.test.resource", "tracked"]));
    wait_for_prompt(prompt);
    let lock_id = project.wait_for_lock();
    project.deny_state_writes();
    project.answer(b"yes\n");
    let output = project.wait();

    assert_save_error(&output);
    assert_release_warning(&project, &output, &lock_id);
}

#[test]
fn state_forget_with_missing_or_replaced_lock_warns_without_force_unlock_advice() {
    for (case, replacement_id) in [("missing", None), ("replaced", Some("other-run-lock"))] {
        let mut project = LockReleaseProject::new();
        project.seed_unknown_state();
        let prompt =
            project.spawn(project.command(&["state", "forget", "mock.test.resource", "tracked"]));
        wait_for_prompt(prompt);
        let lock_id = project.wait_for_lock();
        let (operation_error, release_reason, replacement) = match replacement_id {
            Some(replacement_id) => {
                assert_ne!(lock_id, replacement_id);
                let mut lock: serde_json::Value =
                    serde_json::from_slice(&fs::read(project.lock_path()).unwrap()).unwrap();
                lock["id"] = replacement_id.into();
                let replacement = serde_json::to_vec_pretty(&lock).unwrap();
                fs::write(project.lock_path(), &replacement).unwrap();
                (
                    format!(
                        "Error: Lock no longer held: lock {lock_id} was replaced by {replacement_id}"
                    ),
                    format!("Lock ID mismatch: expected {lock_id}, got {replacement_id}"),
                    Some(replacement),
                )
            }
            None => {
                fs::remove_file(project.lock_path()).unwrap();
                (
                    "Error: Lock no longer held: lock file no longer exists".to_owned(),
                    format!("Lock not found: {lock_id}"),
                    None,
                )
            }
        };
        project.answer(b"yes\n");
        let output = project.wait();

        assert_eq!(output.status.code(), Some(1), "{case}\n{output:#?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.lines().any(|line| line == operation_error),
            "the operation's error must remain the returned error ({case})\n{output:#?}"
        );
        let warning = format!("warning: failed to release the state lock: {release_reason}");
        let release_warnings: Vec<_> = stderr
            .lines()
            .filter(|line| line.starts_with("warning: failed to release the state lock:"))
            .collect();
        assert_eq!(release_warnings, [warning.as_str()], "{case}\n{output:#?}");
        for unwanted in ["The state lock may still be held", "force-unlock"] {
            assert!(
                !stderr.contains(unwanted),
                "{case}: unexpected {unwanted:?}\n{output:#?}"
            );
        }
        match replacement {
            Some(replacement) => assert_eq!(
                fs::read(project.lock_path()).unwrap(),
                replacement,
                "the other run's lock file must remain untouched\n{output:#?}"
            ),
            None => assert!(
                !project.lock_path().exists(),
                "the missing lock must not be recreated\n{output:#?}"
            ),
        }
    }
}

#[test]
fn state_refresh_save_and_release_failures_warn() {
    let mut project = LockReleaseProject::new();
    assert_success(&project.run(&["apply", "--auto-approve"]));
    let mut command = project.command(&["state", "refresh"]);
    command
        .env("CARINA_MOCK_READ_DELAY_MS_FOR", "test.resource.tracked")
        .env("CARINA_MOCK_READ_DELAY_MS", "3000");
    let _ = project.spawn(command);
    let lock_id = project.wait_for_lock();
    project.deny_state_writes();
    // Refresh always saves a non-empty state, even when attributes are unchanged.
    let output = project.wait();

    assert_save_error(&output);
    assert_release_warning(&project, &output, &lock_id);
}

#[test]
fn declined_apply_returns_release_failure_without_warning() {
    let mut project = LockReleaseProject::new();
    let prompt = project.spawn(project.command(&["apply"]));
    wait_for_prompt(prompt);
    let _lock_id = project.wait_for_lock();
    project.deny_state_writes();
    project.answer(b"no\n");
    let output = project.wait();

    assert_eq!(output.status.code(), Some(1), "{output:#?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line == format!("Error: {}", release_error())),
        "{output:#?}"
    );
    assert!(
        !stderr.contains("warning: failed to release"),
        "{output:#?}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Lock released"),
        "{output:#?}"
    );
    assert!(project.lock_path().exists());
}

#[test]
fn interrupted_apply_keeps_exit_130_and_warns_about_release_failure() {
    let mut project = LockReleaseProject::new();
    let prompt = project.spawn(project.command(&["apply"]));
    wait_for_prompt(prompt);
    let lock_id = project.wait_for_lock();
    project.deny_state_writes();
    let pid = project.child.as_ref().unwrap().id();
    // SAFETY: pid is the live child owned by the fixture's kill-on-drop guard.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) }, 0);
    let output = project.wait();

    assert_eq!(output.status.code(), Some(130), "{output:#?}");
    assert_release_warning(&project, &output, &lock_id);
}

#[test]
fn successful_state_refresh_prints_lock_released() {
    let mut project = LockReleaseProject::new();
    assert_success(&project.run(&["apply", "--auto-approve"]));
    let output = project.run(&["state", "refresh"]);

    assert_success(&output);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Lock released"),
        "{output:#?}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("failed to release"),
        "{output:#?}"
    );
    assert!(!project.lock_path().exists());
}

#[test]
fn failed_state_forget_releases_lock_without_success_output_or_warning() {
    let mut project = LockReleaseProject::new();
    assert_success(&project.run(&["apply", "--auto-approve"]));
    let output = project.run(&[
        "state",
        "forget",
        "mock.test.resource",
        "tracked",
        "--auto-approve",
    ]);

    assert_eq!(output.status.code(), Some(1), "{output:#?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.lines().any(|line| line.starts_with(
            "Error: no state row at this address is a create whose outcome is unknown;"
        )),
        "{output:#?}"
    );
    assert!(!stderr.contains("failed to release"), "{output:#?}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("Lock released"),
        "{output:#?}"
    );
    assert!(
        !project.lock_path().exists(),
        "failed operation must still release the lock"
    );
}
