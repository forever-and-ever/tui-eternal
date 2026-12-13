//! The terminal: raw mode, the alternate screen and the reports an app asks for, held by one
//! [`Screen`] and restored however the app ends.

use std::io::{self, ErrorKind, Stdout, Write};
use std::panic;
use std::sync::Once;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Size;
use ratatui::{Frame, Terminal};

// A caught panic can leave the screen alive. Neither that screen nor a
// concurrent restore may outlive the reservation and touch the next screen.
static CLAIMS: AtomicU8 = AtomicU8::new(0);
const SCREEN: u8 = 1;
const RAW: u8 = 2;
const RESTORING: u8 = 4;

fn active() -> bool {
    CLAIMS.load(SeqCst) == SCREEN | RAW
}

fn require_active() -> io::Result<()> {
    if active() {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::NotConnected,
            "screen was restored",
        ))
    }
}

/// Installs the panic hook once per process.
static HOOK: Once = Once::new();

/// What the terminal reports beyond keys and resizes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reports {
    /// Mouse buttons, motion and the wheel.
    pub mouse: bool,
    /// Focus gained and lost.
    pub focus: bool,
    /// Pastes, as one event rather than as keystrokes.
    pub paste: bool,
}

/// The terminal in raw mode on the alternate screen, its cursor hidden, until the screen drops.
///
/// Dropping the screen, a panic or a hangup restores the terminal exactly once.
#[derive(Debug)]
pub struct Screen {
    terminal: Terminal<CrosstermBackend<Output>>,
    _engaged: Engaged,
}

impl Screen {
    /// Takes the terminal and enables `reports`.
    ///
    /// # Errors
    ///
    /// The terminal's refusal of raw mode or of a setup write, and [`ErrorKind::ResourceBusy`]
    /// while another screen holds the terminal. A panic during setup can interrupt it
    /// with [`ErrorKind::NotConnected`].
    pub fn open(reports: Reports) -> io::Result<Self> {
        if CLAIMS.compare_exchange(0, SCREEN, SeqCst, SeqCst).is_err() {
            return Err(io::Error::new(
                ErrorKind::ResourceBusy,
                "another screen holds the terminal",
            ));
        }
        let engaged = Engaged;
        HOOK.call_once(|| {
            let previous = panic::take_hook();
            panic::set_hook(Box::new(move |info| {
                release();
                previous(info);
            }));
        });
        enable_raw_mode()?;
        CLAIMS.store(SCREEN | RAW, SeqCst);
        let mut output = Output(io::stdout());
        execute!(output, EnterAlternateScreen, Hide)?;
        if reports.mouse {
            execute!(output, EnableMouseCapture)?;
        }
        if reports.focus {
            execute!(output, EnableFocusChange)?;
        }
        if reports.paste {
            execute!(output, EnableBracketedPaste)?;
        }
        let screen = Self {
            terminal: Terminal::new(CrosstermBackend::new(output))?,
            _engaged: engaged,
        };
        require_active()?;
        Ok(screen)
    }

    /// Draws one frame.
    ///
    /// # Errors
    ///
    /// The terminal's refusal of the frame's writes, or [`ErrorKind::NotConnected`] if a
    /// panic restored the terminal. Drop this screen before opening another.
    pub fn draw(&mut self, render: impl FnOnce(&mut Frame<'_>)) -> io::Result<()> {
        require_active()?;
        self.terminal.draw(render)?;
        require_active()
    }

    /// The terminal's size, in cells.
    ///
    /// # Errors
    ///
    /// The terminal's refusal to report its size.
    pub fn size(&self) -> io::Result<Size> {
        self.terminal.size()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // Silence ratatui's final cursor write before the terminal field drops.
        release();
    }
}

/// The screen's hold on the terminal's modes, which it restores on drop unless a panic did first.
#[derive(Debug)]
struct Engaged;

impl Drop for Engaged {
    fn drop(&mut self) {
        release();
        CLAIMS.fetch_and(!SCREEN, SeqCst);
    }
}

/// Restores the terminal, once per engagement: a panic restores it before its report prints, and
/// the unwinding screen must not restore it again, which would move the cursor over the report.
fn release() {
    if CLAIMS
        .compare_exchange(SCREEN | RAW, SCREEN | RESTORING, SeqCst, SeqCst)
        .is_ok()
    {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableFocusChange,
            DisableMouseCapture,
            Show,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
        CLAIMS.fetch_and(!RESTORING, SeqCst);
    }
}

/// Ratatui writes on drop even after panic restoration. That write must
/// neither disturb the panic report nor trigger a second panic on hangup.
#[derive(Debug)]
struct Output(Stdout);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut output = self.0.lock();
        if active() {
            output.write(bytes)
        } else {
            Ok(bytes.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut output = self.0.lock();
        if active() { output.flush() } else { Ok(()) }
    }
}
