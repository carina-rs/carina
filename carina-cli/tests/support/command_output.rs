#![allow(dead_code)]

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const CHILD_LIMIT: Duration = Duration::from_secs(300);
const TEST_LIMIT: Duration = Duration::from_secs(540);
static TEST_DEADLINE: OnceLock<Instant> = OnceLock::new();

type Reader = JoinHandle<io::Result<Vec<u8>>>;

/// Captures both pipes while retaining ownership of the child until it is reaped.
pub struct CapturedChild {
    child: Option<Child>,
    stdout: Option<Reader>,
    stderr: Option<Reader>,
    test_deadline: Instant,
}

fn read_pipe(mut pipe: impl Read + Send + 'static) -> Reader {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

impl CapturedChild {
    pub fn spawn(command: &mut Command) -> Self {
        command.stdin(Stdio::null());
        Self::spawn_with_stdin(command)
    }

    pub fn spawn_with_stdin(command: &mut Command) -> Self {
        let test_deadline = *TEST_DEADLINE.get_or_init(|| Instant::now() + TEST_LIMIT);
        // wall-clock-ok: hang guard that kills and reaps a stuck fixture child.
        assert!(
            Instant::now() < test_deadline,
            "test command budget exhausted before spawning a child"
        );
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn fixture child");
        // Install the guard before allocating reader threads, so a panic during
        // pipe setup also kills and reaps the process.
        let mut captured = Self {
            child: Some(child),
            stdout: None,
            stderr: None,
            test_deadline,
        };
        captured.stdout = Some(read_pipe(
            captured.child.as_mut().unwrap().stdout.take().unwrap(),
        ));
        captured.stderr = Some(read_pipe(
            captured.child.as_mut().unwrap().stderr.take().unwrap(),
        ));
        captured
    }

    pub fn id(&self) -> u32 {
        self.child.as_ref().expect("child has not been reaped").id()
    }

    fn kill_and_reap(&mut self) -> ExitStatus {
        let child = self.child.as_mut().expect("child has not been reaped");
        // Child::kill sends SIGKILL on Unix, including when SIGTERM is ignored.
        let _ = child.kill();
        let status = child.wait().expect("reap fixture child after SIGKILL");
        self.child = None;
        status
    }

    fn finish_output(&mut self, status: ExitStatus) -> Output {
        let stdout = self
            .stdout
            .take()
            .unwrap()
            .join()
            .expect("stdout reader panicked")
            .expect("read fixture stdout");
        let stderr = self
            .stderr
            .take()
            .unwrap()
            .join()
            .expect("stderr reader panicked")
            .expect("read fixture stderr");
        Output {
            status,
            stdout,
            stderr,
        }
    }

    pub fn wait_with_deadline(mut self, limit: Duration) -> Output {
        let deadline = (Instant::now() + limit.min(CHILD_LIMIT)).min(self.test_deadline);
        loop {
            if let Some(status) = self
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .expect("poll fixture child")
            {
                self.child = None;
                return self.finish_output(status);
            }
            // wall-clock-ok: hang guard that kills and reaps a stuck fixture child.
            if Instant::now() >= deadline {
                let status = self.kill_and_reap();
                let output = self.finish_output(status);
                panic!(
                    "fixture child exceeded its deadline and was killed and reaped\npartial stdout:\n{}\npartial stderr:\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for CapturedChild {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.stdout.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.stderr.take() {
            let _ = reader.join();
        }
    }
}

pub fn output(command: &mut Command) -> Output {
    CapturedChild::spawn(command).wait_with_deadline(CHILD_LIMIT)
}
