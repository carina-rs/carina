//! One process-wide owner for diagnostics, terminal restoration, and exit.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::cursor::CursorState;

static EXIT: ExitGate = ExitGate {
    started: AtomicBool::new(false),
};

/// A final diagnostic, preserving already-rendered application error text.
pub enum ExitMessage<'a> {
    Line(&'a str),
    Text(&'a str),
}

/// Exit once. A competing caller parks while the winning exit is in progress.
/// The winning claim writes the final diagnostic to `messages` before exiting.
pub fn exit(
    cursor: &CursorState,
    code: i32,
    message: Option<ExitMessage<'_>>,
    messages: &mut dyn Write,
) -> ! {
    let claim = EXIT.claim().unwrap_or_else(|| {
        loop {
            std::thread::park();
        }
    });
    #[expect(
        clippy::disallowed_methods,
        reason = "the CLI exit gate owns the sole raw exit after claiming terminal restoration and reporting"
    )]
    let exit = std::process::exit;
    claim.finish(
        code,
        message,
        messages,
        || {
            carina_tui::terminal::restore_terminal_for_exit();
            cursor.restore();
        },
        exit,
    )
}

#[derive(Default)]
struct ExitGate {
    started: AtomicBool,
}

impl ExitGate {
    fn claim(&self) -> Option<ExitClaim> {
        self.started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| ExitClaim { _private: () })
    }
}

struct ExitClaim {
    _private: (),
}

impl ExitClaim {
    fn finish<R>(
        self,
        code: i32,
        message: Option<ExitMessage<'_>>,
        writer: &mut dyn Write,
        restore: impl FnOnce(),
        exit: impl FnOnce(i32) -> R,
    ) -> R {
        restore();
        match message {
            Some(ExitMessage::Line(message)) => {
                let _ = writeln!(writer, "{message}");
            }
            Some(ExitMessage::Text(message)) => {
                let _ = writer.write_all(message.as_bytes());
            }
            None => {}
        }
        exit(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Barrier};

    #[test]
    fn exit_gate_concurrent_callers_restore_report_and_exit_once() {
        let gate = Arc::new(ExitGate::default());
        let start = Arc::new(Barrier::new(8));
        let restored = Arc::new(AtomicUsize::new(0));
        let exited = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (gate, start, restored, exited) = (
                    gate.clone(),
                    start.clone(),
                    restored.clone(),
                    exited.clone(),
                );
                std::thread::spawn(move || {
                    start.wait();
                    let mut output = Vec::new();
                    if let Some(claim) = gate.claim() {
                        claim.finish(
                            130,
                            Some(ExitMessage::Text("one exit\n")),
                            &mut output,
                            || {
                                restored.fetch_add(1, Ordering::SeqCst);
                            },
                            |code| {
                                assert_eq!(code, 130);
                                exited.fetch_add(1, Ordering::SeqCst);
                            },
                        );
                    }
                    output
                })
            })
            .collect();
        let output: Vec<_> = threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(restored.load(Ordering::SeqCst), 1);
        assert_eq!(exited.load(Ordering::SeqCst), 1);
        assert_eq!(output, b"one exit\n");
    }

    #[test]
    fn exit_broken_message_sink_still_restores_and_exits() {
        struct BrokenPipe;
        impl Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let restored = AtomicBool::new(false);
        let result = ExitGate::default().claim().unwrap().finish(
            2,
            Some(ExitMessage::Line("test exit")),
            &mut BrokenPipe,
            || {
                restored.store(true, Ordering::SeqCst);
            },
            |code| {
                assert!(restored.load(Ordering::SeqCst));
                code
            },
        );
        assert_eq!(result, 2);
    }
}
