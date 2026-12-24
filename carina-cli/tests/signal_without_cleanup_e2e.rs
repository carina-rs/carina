#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tempfile::TempDir;

#[test]
fn plan_exits_on_one_sigterm_during_synchronous_provider_load() {
    let wasm = wasm_mock_path();
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let handshake = TempDir::new().unwrap();
    let source = project.path().join("provider.wasm");
    fs::copy(wasm, &source).unwrap();
    fs::write(
        project.path().join("providers.crn"),
        format!(
            "provider mock {{ source = \"file://{}\" }}\n",
            source.display()
        ),
    )
    .unwrap();
    fs::write(
        project.path().join("main.crn"),
        "let guarded = mock.test.short_budget { create_mode = \"normal\" }\n",
    )
    .unwrap();
    fs::write(
        project.path().join("backend.crn"),
        "backend local { path = \"carina.state.json\" }\n",
    )
    .unwrap();
    let init = carina(project.path(), home.path())
        .args([
            "init",
            ".",
            "--accept-egress",
            &format!("file://{}", source.display()),
        ])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let mut child = CapturedChild::spawn(
        carina(project.path(), home.path())
            .args(["plan", "."])
            .env("CARINA_TEST_PROVIDER_LOAD_HANDSHAKE_DIR", handshake.path()),
    );
    child.wait_for_file(&handshake.path().join("ready"));
    child.signal(libc::SIGTERM);
    let status = child.wait(Duration::from_secs(3));
    let (stdout, stderr) = child.finish();
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(130),
        "one SIGTERM must exit during synchronous provider loading\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("Plan:"),
        "interrupted plan was displayed: {stdout}"
    );
}

#[test]
fn plan_exits_on_one_sigterm_during_async_drift_handshake() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let handshake = TempDir::new().unwrap();
    builtin_project(project.path());
    // The drift handshake runs only when a state snapshot existed at T0.
    fs::write(
        project.path().join("carina.state.json"),
        serde_json::to_vec(&carina_state::StateFile::new()).unwrap(),
    )
    .unwrap();
    let mut child = CapturedChild::spawn(
        carina(project.path(), home.path())
            .args(["plan", "."])
            .env("CARINA_TEST_PLAN_DRIFT_HANDSHAKE_DIR", handshake.path()),
    );
    child.wait_for_file(&handshake.path().join("t0_done"));
    child.signal(libc::SIGTERM);
    let status = child.wait(Duration::from_secs(3));
    let (stdout, stderr) = child.finish();
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(130),
        "one SIGTERM must exit a plan without cleanup\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(!stdout.contains("Plan:"));
}

#[test]
fn unlocked_apply_keeps_cleanup_obligation_after_first_sigterm() {
    let project = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    builtin_project(project.path());
    let ready = project.path().join("blocked-create-ready");
    let mut child = CapturedChild::spawn(
        carina(project.path(), home.path())
            .args([
                "apply",
                ".",
                "--lock=false",
                "--auto-approve",
                "--parallelism",
                "1",
            ])
            .env(
                "CARINA_MOCK_STATE_FILE",
                project.path().join("mock-provider-state.json"),
            )
            .env("CARINA_MOCK_CREATE_DELAY_MS_FOR", "test.resource.z_blocked")
            .env("CARINA_MOCK_CREATE_DELAY_MS", "60000")
            .env("CARINA_MOCK_CREATE_READY_PATH", &ready),
    );
    child.wait_for_file(&ready);
    child.signal(libc::SIGTERM);
    child.wait_for_stderr("Interrupted! Cleaning up before exit...");
    assert!(
        child.wait(Duration::from_millis(200)).is_none(),
        "first signal must allow the in-flight operation to drain"
    );
    child.signal(libc::SIGTERM);
    let status = child.wait(Duration::from_secs(3));
    let (stdout, stderr) = child.finish();
    assert_eq!(
        status.and_then(|s| s.code()),
        Some(130),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.contains("Interrupted! Cleaning up before exit..."));
    assert!(!stderr.contains("no cleanup in progress"), "{stderr}");
    let state = carina_state::load_state(
        &fs::read_to_string(project.path().join("carina.state.json")).unwrap(),
    )
    .unwrap();
    assert!(
        state
            .find_resource("mock", "test.resource", "a_completed")
            .is_some()
    );
    assert!(
        matches!(
            state
                .find_resource("mock", "test.resource", "z_blocked")
                .map(|row| row.current()),
            Some(carina_state::CurrentInstance::CreateOutcomeUnknown { .. })
        ),
        "the dispatched create abandoned during cleanup must retain its outcome-unknown record"
    );
    assert!(stderr.contains("Cancellation cleanup: state flushed."));
}

fn carina(project: &Path, home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_carina"));
    command
        .current_dir(project)
        .env("HOME", home)
        .env("CARINA_TEST_HOME", home)
        .env("CARINA_TRUST_RECORD_DIR", home.join(".carina/trust"))
        .env("CARINA_PLUGIN_CACHE_DIR", home.join(".carina/plugin-cache"))
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE");
    command
}

fn builtin_project(project: &Path) {
    fs::write(project.join("main.crn"), "provider mock {}\nlet a_completed = mock.test.resource { name = \"a_completed\" }\nlet z_blocked = mock.test.resource { name = \"z_blocked\" }\n").unwrap();
    fs::write(
        project.join("backend.crn"),
        "backend local { path = \"carina.state.json\" }\n",
    )
    .unwrap();
    fs::write(
        project.join("carina-backend.lock"),
        "{\"backend_type\":\"local\",\"attributes\":{\"path\":\"carina.state.json\"}}\n",
    )
    .unwrap();
}

fn wasm_mock_path() -> PathBuf {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("CLI crate has a workspace parent")
        .to_path_buf();
    ["carina_provider_mock.wasm", "carina-provider-mock.wasm"]
        .into_iter()
        .map(|name| workspace.join("target/wasm32-wasip2/debug").join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| {
            panic!(
                "build the e2e provider fixture first: \
                 cargo build -p carina-provider-mock --target wasm32-wasip2"
            )
        })
}

struct CapturedChild {
    child: Child,
    stdout: Option<JoinHandle<String>>,
    stderr: Option<JoinHandle<String>>,
    lines: Receiver<String>,
}

impl CapturedChild {
    fn wait_for_file(&mut self, path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !path.exists() {
            let status = self.child.try_wait().unwrap();
            // wall-clock-ok: hang guard for readiness from a real child process.
            if status.is_some() || Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let stdout = self.stdout.take().unwrap().join().unwrap();
                let stderr = self.stderr.take().unwrap().join().unwrap();
                panic!(
                    "missing readiness file {}; status {status:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    path.display()
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stdout = thread::spawn(move || {
            let mut captured = String::new();
            stdout.read_to_string(&mut captured).unwrap();
            captured
        });
        let (tx, lines) = mpsc::channel();
        let stderr = thread::spawn(move || {
            let mut captured = String::new();
            for line in BufReader::new(stderr).lines() {
                let line = line.unwrap();
                captured.push_str(&line);
                captured.push('\n');
                let _ = tx.send(line);
            }
            captured
        });
        Self {
            child,
            stdout: Some(stdout),
            stderr: Some(stderr),
            lines,
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: the PID belongs to our live child, and signal is a libc signal constant.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, signal) },
            0
        );
    }

    fn wait(&mut self, duration: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + duration;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            // wall-clock-ok: bound a real child process's signal-to-exit response.
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_stderr(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // wall-clock-ok: hang guard for stderr from a real child process.
            let line = self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("stderr never contained {needle:?}"));
            if line.contains(needle) {
                return;
            }
        }
    }

    fn finish(mut self) -> (String, String) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let stdout = self.stdout.take().unwrap();
        let stderr = self.stderr.take().unwrap();
        (stdout.join().unwrap(), stderr.join().unwrap())
    }
}

impl Drop for CapturedChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
