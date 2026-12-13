//! Terminal modes whose restoration must also survive `process::exit`.

use std::io;
use std::sync::{Mutex, PoisonError};

use crossterm::cursor::{Hide, Show};
use crossterm::execute;
#[allow(
    clippy::disallowed_types,
    reason = "TerminalGuard owns screen entry and restoration"
)]
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};

static TERMINAL: Mutex<TerminalState> = Mutex::new(TerminalState {
    active: None,
    exiting: false,
});

/// Own a raw-mode session, optionally with an alternate screen and hidden cursor.
///
/// Entry and restoration share the process registry's mutex. Drop restores on
/// ordinary return or unwind; [`restore_terminal_for_exit`] covers immediate exit.
pub struct TerminalGuard {
    _private: (),
}

impl TerminalGuard {
    /// Enter raw mode for terminal input without changing screens.
    pub fn raw_mode() -> io::Result<Self> {
        Self::enter(TerminalMode::Raw)
    }

    /// Enter a raw-mode alternate screen with a hidden cursor.
    pub fn alternate_screen() -> io::Result<Self> {
        Self::enter(TerminalMode::AlternateScreen)
    }

    fn enter(mode: TerminalMode) -> io::Result<Self> {
        TERMINAL
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .enter(mode, &mut SystemTerminal)?;
        Ok(Self { _private: () })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TERMINAL
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .restore(&mut SystemTerminal);
    }
}

/// Restore an active session before exiting without running destructors.
///
/// An idle registry emits nothing. Once exit starts, new entries are refused,
/// so a command cannot re-enable terminal modes after this restoration.
pub fn restore_terminal_for_exit() {
    restore_for_exit(&TERMINAL, &mut SystemTerminal);
}

fn restore_for_exit(state: &Mutex<TerminalState>, terminal: &mut impl TerminalIo) {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    state.exiting = true;
    state.restore(terminal);
}

#[derive(Clone, Copy)]
enum TerminalMode {
    Raw,
    AlternateScreen,
}

#[derive(Default)]
struct EnteredModes {
    raw: bool,
    alternate_screen: bool,
    cursor_hidden: bool,
}

impl EnteredModes {
    fn restore(self, terminal: &mut impl TerminalIo) {
        if self.raw {
            let _ = terminal.apply(Action::DisableRawMode);
        }
        if self.alternate_screen {
            let _ = terminal.apply(Action::LeaveAlternateScreen);
        }
        if self.cursor_hidden {
            let _ = terminal.apply(Action::ShowCursor);
        }
    }
}

#[derive(Default)]
struct TerminalState {
    active: Option<EnteredModes>,
    exiting: bool,
}

impl TerminalState {
    fn enter(&mut self, mode: TerminalMode, terminal: &mut impl TerminalIo) -> io::Result<()> {
        if self.exiting || self.active.is_some() {
            return Err(io::Error::other("terminal session unavailable"));
        }
        let mut entered = EnteredModes::default();
        let result = (|| {
            terminal.apply(Action::EnableRawMode)?;
            entered.raw = true;
            if matches!(mode, TerminalMode::AlternateScreen) {
                terminal.apply(Action::EnterAlternateScreen)?;
                entered.alternate_screen = true;
                terminal.apply(Action::HideCursor)?;
                entered.cursor_hidden = true;
            }
            Ok(())
        })();
        match result {
            Ok(()) => self.active = Some(entered),
            Err(error) => {
                entered.restore(terminal);
                return Err(error);
            }
        }
        Ok(())
    }

    fn restore(&mut self, terminal: &mut impl TerminalIo) {
        if let Some(entered) = self.active.take() {
            entered.restore(terminal);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    EnableRawMode,
    DisableRawMode,
    EnterAlternateScreen,
    LeaveAlternateScreen,
    HideCursor,
    ShowCursor,
}

trait TerminalIo {
    fn apply(&mut self, action: Action) -> io::Result<()>;
}

struct SystemTerminal;

#[allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::disallowed_macros,
    reason = "TerminalGuard records and restores every mode change"
)]
impl TerminalIo for SystemTerminal {
    fn apply(&mut self, action: Action) -> io::Result<()> {
        match action {
            Action::EnableRawMode => crossterm::terminal::enable_raw_mode(),
            Action::DisableRawMode => crossterm::terminal::disable_raw_mode(),
            Action::EnterAlternateScreen => execute!(io::stdout(), EnterAlternateScreen),
            Action::LeaveAlternateScreen => execute!(io::stdout(), LeaveAlternateScreen),
            Action::HideCursor => execute!(io::stdout(), Hide),
            Action::ShowCursor => execute!(io::stdout(), Show),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingTerminal {
        actions: Vec<Action>,
        fail: Option<Action>,
    }

    impl TerminalIo for RecordingTerminal {
        fn apply(&mut self, action: Action) -> io::Result<()> {
            self.actions.push(action);
            if self.fail == Some(action) {
                Err(io::Error::other("test terminal failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn terminal_exit_restores_active_tui_session_once_and_refuses_late_entry() {
        let state = Mutex::new(TerminalState::default());
        let mut terminal = RecordingTerminal::default();
        state
            .lock()
            .unwrap()
            .enter(TerminalMode::AlternateScreen, &mut terminal)
            .unwrap();
        terminal.actions.clear();
        restore_for_exit(&state, &mut terminal);
        assert_eq!(
            terminal.actions,
            [
                Action::DisableRawMode,
                Action::LeaveAlternateScreen,
                Action::ShowCursor
            ]
        );
        terminal.actions.clear();
        restore_for_exit(&state, &mut terminal);
        state.lock().unwrap().restore(&mut terminal);
        assert!(
            state
                .lock()
                .unwrap()
                .enter(TerminalMode::Raw, &mut terminal)
                .is_err()
        );
        assert!(terminal.actions.is_empty());
    }

    #[test]
    fn terminal_exit_restores_raw_mode_without_screen_commands() {
        let state = Mutex::new(TerminalState::default());
        let mut terminal = RecordingTerminal::default();
        state
            .lock()
            .unwrap()
            .enter(TerminalMode::Raw, &mut terminal)
            .unwrap();
        terminal.actions.clear();
        restore_for_exit(&state, &mut terminal);
        assert_eq!(terminal.actions, [Action::DisableRawMode]);
    }

    #[test]
    fn terminal_exit_is_silent_without_a_session() {
        let mut terminal = RecordingTerminal::default();
        restore_for_exit(&Mutex::new(TerminalState::default()), &mut terminal);
        assert!(terminal.actions.is_empty());
    }

    #[test]
    fn terminal_normal_restore_allows_later_sessions() {
        let mut state = TerminalState::default();
        let mut terminal = RecordingTerminal::default();
        state.enter(TerminalMode::Raw, &mut terminal).unwrap();
        state.restore(&mut terminal);
        state.restore(&mut terminal);
        assert_eq!(
            terminal.actions,
            [Action::EnableRawMode, Action::DisableRawMode]
        );
        state.enter(TerminalMode::Raw, &mut terminal).unwrap();
        state.restore(&mut terminal);
    }

    #[test]
    fn terminal_partial_entry_restores_only_entered_modes() {
        let mut state = TerminalState::default();
        let mut terminal = RecordingTerminal {
            fail: Some(Action::EnterAlternateScreen),
            ..Default::default()
        };
        assert!(
            state
                .enter(TerminalMode::AlternateScreen, &mut terminal)
                .is_err()
        );
        assert_eq!(
            terminal.actions,
            [
                Action::EnableRawMode,
                Action::EnterAlternateScreen,
                Action::DisableRawMode
            ]
        );
        assert!(state.active.is_none());
    }

    #[test]
    fn terminal_restore_continues_after_an_io_error() {
        let mut state = TerminalState::default();
        let mut terminal = RecordingTerminal::default();
        state
            .enter(TerminalMode::AlternateScreen, &mut terminal)
            .unwrap();
        terminal.actions.clear();
        terminal.fail = Some(Action::DisableRawMode);
        state.restore(&mut terminal);
        assert_eq!(
            terminal.actions,
            [
                Action::DisableRawMode,
                Action::LeaveAlternateScreen,
                Action::ShowCursor
            ]
        );
    }
}
