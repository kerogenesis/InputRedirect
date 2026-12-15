//! Windows console setup, drawing and best-effort restoration.

use std::io::{Write, stdout};
use std::sync::OnceLock;

use windows::Win32::System::Console::{
    CONSOLE_CURSOR_INFO, CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, COORD,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, FlushConsoleInputBuffer, GetConsoleCursorInfo,
    GetConsoleMode, GetConsoleOutputCP, GetConsoleScreenBufferInfo, GetStdHandle, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleCursorInfo, SetConsoleCursorPosition, SetConsoleMode,
    SetConsoleOutputCP,
};
use windows::core::BOOL;

const UTF8: u32 = 65001;

/// Mode and cursor visibility are optional because their queries can fail independently.
struct Original {
    code_page: u32,
    mode: Option<CONSOLE_MODE>,
    cursor_visible: Option<bool>,
}

static ORIGINAL: OnceLock<Original> = OnceLock::new();

/// Prepares the console for drawing. Called once, at startup.
pub fn claim_console() {
    let mut original = Original {
        code_page: UTF8,
        mode: None,
        cursor_visible: None,
    };

    // SAFETY: every call below only reads or writes console attributes of the
    // handles this process already owns.
    unsafe {
        original.code_page = GetConsoleOutputCP();
        let _ = SetConsoleOutputCP(UTF8);

        if let Ok(output) = GetStdHandle(STD_OUTPUT_HANDLE) {
            let mut mode = CONSOLE_MODE::default();
            if GetConsoleMode(output, &mut mode).is_ok() {
                original.mode = Some(mode);
                let _ = SetConsoleMode(output, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }

            let mut info = CONSOLE_CURSOR_INFO::default();
            if GetConsoleCursorInfo(output, &mut info).is_ok() {
                original.cursor_visible = Some(info.bVisible.as_bool());
            }
        }
    }

    let _ = ORIGINAL.set(original);

    show_cursor(false);
}

/// Restores saved settings only if this process claimed the console.
pub fn release_console() {
    restore_console(ORIGINAL.get(), write_text);
}

fn restore_console(original: Option<&Original>, write: impl FnOnce(&str)) {
    let Some(original) = original else {
        return;
    };

    write("\x1b[0m\r\n");
    // A claimed console with an unknown initial cursor must not be left hidden.
    show_cursor(original.cursor_visible.unwrap_or(true));

    // SAFETY: the attributes written back are the ones read at startup from the
    // handles this process owns.
    unsafe {
        if let Some(mode) = original.mode
            && let Ok(output) = GetStdHandle(STD_OUTPUT_HANDLE)
        {
            let _ = SetConsoleMode(output, mode);
        }
        let _ = SetConsoleOutputCP(original.code_page);
    }
}

/// Writes a whole frame in one call, starting at the top of the window.
///
/// One write instead of one per line is the difference between a screen that
/// appears and a screen that visibly builds itself up.
pub(super) fn write_frame(frame: &str) {
    move_to_top();
    write_text(frame);
}

/// Writes text where the cursor currently is. Used while the program is still
/// starting up and the lines are meant to scroll past.
pub(super) fn write_text(text: &str) {
    let mut output = stdout().lock();
    let _ = output.write_all(text.as_bytes());
    let _ = output.flush();
}

/// Throws away key presses that arrived while the program was busy.
///
/// Without this a key held down for a moment queues up repeats, and the menu
/// then works through them long after the key was released.
pub(super) fn flush_input() {
    // SAFETY: the standard input handle belongs to this process.
    unsafe {
        if let Ok(input) = GetStdHandle(STD_INPUT_HANDLE) {
            let _ = FlushConsoleInputBuffer(input);
        }
    }
}

/// The cursor is hidden while a frame is drawn and shown again at the place
/// where the user is supposed to type.
pub(super) fn show_cursor(visible: bool) {
    // SAFETY: the cursor info is read back before it is written, so only the
    // visibility flag changes.
    unsafe {
        let Ok(output) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return;
        };

        let mut info = CONSOLE_CURSOR_INFO::default();
        if GetConsoleCursorInfo(output, &mut info).is_err() {
            return;
        }

        info.bVisible = BOOL::from(visible);
        let _ = SetConsoleCursorInfo(output, &info);
    }
}

/// Puts the cursor at the top of the visible window, so the next frame
/// overwrites the previous one. Whatever scrolled past before the screen took
/// over stays in the scrollback.
fn move_to_top() {
    // SAFETY: the handle belongs to this process, and the info structure is
    // filled in by Windows before it is read.
    unsafe {
        let Ok(output) = GetStdHandle(STD_OUTPUT_HANDLE) else {
            return;
        };

        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if GetConsoleScreenBufferInfo(output, &mut info).is_err() {
            return;
        }

        let top = COORD {
            X: 0,
            Y: info.srWindow.Top,
        };
        let _ = SetConsoleCursorPosition(output, top);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaving_before_console_setup_preserves_plain_text_output() {
        let mut output = String::new();
        restore_console(None, |text| output.push_str(text));
        assert!(output.is_empty());
    }
}
