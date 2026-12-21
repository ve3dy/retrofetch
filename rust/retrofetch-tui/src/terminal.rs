//! RAII terminal lifecycle guard, panic-safe restoration, and terminal capability checks.

use std::io::{self, IsTerminal, Stdout, Write};
use std::ops::{Deref, DerefMut};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

/// Concrete Ratatui terminal type backed by Crossterm on stdout.
pub type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK_INSTALLED: Once = Once::new();

/// Check whether the current stdout/environment supports running the interactive TUI.
///
/// Mirrors `retrofetch/cli.py:tui` checks for interactive TTY, MSYS2/MinGW (`MSYSTEM`),
/// and PowerShell ISE (`PSEDIT`).
pub fn is_supported_terminal() -> Result<(), String> {
    let is_tty = io::stdout().is_terminal();
    let msystem = std::env::var("MSYSTEM").ok();
    let psedit = std::env::var("PSEDIT").ok();
    check_supported_terminal(is_tty, msystem.as_deref(), psedit.as_deref())
}

/// Deterministic helper behind [`is_supported_terminal`] for unit testing.
pub fn check_supported_terminal(
    is_tty: bool,
    msystem: Option<&str>,
    psedit: Option<&str>,
) -> Result<(), String> {
    if !is_tty {
        return Err("retrofetch tui requires an interactive terminal".to_string());
    }
    if msystem.is_some_and(|v| !v.is_empty()) {
        return Err(
            "MSYS2 / MinGW is not supported. Use Windows Terminal or a native POSIX shell."
                .to_string(),
        );
    }
    if psedit.is_some_and(|v| !v.is_empty()) {
        return Err("PowerShell ISE is not supported. Use Windows Terminal.".to_string());
    }
    Ok(())
}

/// Idempotently restore terminal modes (bracketed paste, mouse capture, cursor,
/// alternate screen, raw mode). Ignores individual step errors so later steps still run.
fn restore_terminal_state() -> io::Result<()> {
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return Ok(());
    }

    let mut first_err: Option<io::Error> = None;
    let mut stdout = io::stdout();

    if let Err(err) = execute!(
        stdout,
        DisableBracketedPaste,
        DisableMouseCapture,
        Show,
        LeaveAlternateScreen
    ) {
        first_err.get_or_insert(err);
    }
    if let Err(err) = stdout.flush() {
        first_err.get_or_insert(err);
    }
    if let Err(err) = disable_raw_mode() {
        first_err.get_or_insert(err);
    }

    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn install_panic_hook() {
    PANIC_HOOK_INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic_info| {
            let _ = restore_terminal_state();
            previous(panic_info);
        }));
    });
}

/// RAII guard owning an initialized Ratatui terminal in raw + alternate-screen mode.
///
/// Restores all terminal modes on [`Drop`] and via a chained panic hook installed
/// before raw mode is entered.
pub struct TerminalGuard {
    terminal: TuiTerminal,
}

impl TerminalGuard {
    /// Enter raw mode, alternate screen, mouse capture, and bracketed paste,
    /// hiding the cursor and installing a chained panic hook.
    pub fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);

        let mut stdout = io::stdout();
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste,
            Hide
        ) {
            let _ = restore_terminal_state();
            return Err(err);
        }

        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(term) => term,
            Err(err) => {
                let _ = restore_terminal_state();
                return Err(err);
            }
        };

        if let Err(err) = terminal.clear() {
            let _ = restore_terminal_state();
            return Err(err);
        }

        Ok(Self { terminal })
    }

    /// Borrow the underlying Ratatui terminal.
    #[must_use]
    pub fn terminal(&self) -> &TuiTerminal {
        &self.terminal
    }

    /// Mutably borrow the underlying Ratatui terminal.
    #[must_use]
    pub fn terminal_mut(&mut self) -> &mut TuiTerminal {
        &mut self.terminal
    }

    /// Explicitly restore terminal state before drop (idempotent).
    pub fn restore(&mut self) -> io::Result<()> {
        restore_terminal_state()
    }
}

impl Deref for TerminalGuard {
    type Target = TuiTerminal;

    fn deref(&self) -> &Self::Target {
        &self.terminal
    }
}

impl DerefMut for TerminalGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.terminal
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_terminal_checks_tty_msystem_and_psedit() {
        assert!(check_supported_terminal(true, None, None).is_ok());
        assert!(check_supported_terminal(true, Some(""), Some("")).is_ok());

        let err = check_supported_terminal(false, None, None).unwrap_err();
        assert!(err.contains("interactive terminal"));

        let err = check_supported_terminal(true, Some("MINGW64"), None).unwrap_err();
        assert!(err.contains("MSYS2"));

        let err = check_supported_terminal(true, None, Some("1")).unwrap_err();
        assert!(err.contains("PowerShell ISE"));
    }

    #[test]
    fn restore_when_inactive_is_idempotent_noop() {
        // Without entering raw mode, restore is a safe no-op.
        assert!(restore_terminal_state().is_ok());
        assert!(restore_terminal_state().is_ok());
    }
}
