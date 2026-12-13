#![cfg(unix)]

#[path = "support/command_output.rs"]
mod command_output;

use command_output::CapturedChild;
use std::process::Command;
use std::time::Duration;

fn hung_child() -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "trap '' TERM; printf 'captured stdout\\n'; printf 'captured stderr\\n' >&2; exec sleep 600"]);
    command
}

fn assert_reaped(pid: u32) {
    let mut status = 0;
    // A reaped child is no longer waitable by this parent.
    let result = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    let error = std::io::Error::last_os_error().raw_os_error();
    if result == 0 {
        // A failing guard regression must not leave the probe running either.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
            libc::waitpid(pid as libc::pid_t, &mut status, 0);
        }
    }
    assert_eq!(result, -1, "child {pid} is still alive or was not reaped");
    assert_eq!(error, Some(libc::ECHILD));
}

#[test]
fn deadline_sigkills_and_reaps_a_child_that_ignores_sigterm_with_partial_output() {
    let child = CapturedChild::spawn(&mut hung_child());
    let pid = child.id();
    let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        child.wait_with_deadline(Duration::from_secs(2));
    }))
    .expect_err("the deadline must fail the test");
    let message = error.downcast_ref::<String>().expect("deadline diagnostic");
    assert!(message.contains("killed and reaped"), "{message}");
    assert!(message.contains("captured stdout"), "{message}");
    assert!(message.contains("captured stderr"), "{message}");
    assert_reaped(pid);
}

#[test]
fn panic_guard_sigkills_and_reaps_the_child() {
    let child = CapturedChild::spawn(&mut hung_child());
    let pid = child.id();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = child;
        panic!("simulate a fixture panic before waiting");
    }));
    assert!(result.is_err());
    assert_reaped(pid);
}

#[test]
fn captures_stdout_and_stderr_larger_than_the_pipe_buffers() {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "dd if=/dev/zero bs=65536 count=4 2>/dev/null; dd if=/dev/zero bs=65536 count=4 >&2 2>/dev/null"]);
    let output = command_output::output(&mut command);
    assert!(output.status.success());
    assert_eq!(output.stdout.len(), 4 * 65536);
    assert_eq!(output.stderr.len(), 4 * 65536);
}
