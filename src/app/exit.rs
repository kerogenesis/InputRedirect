//! Normal exit and console events share cleanup. Windows can terminate the
//! process without running destructors once the console handler returns.

use std::panic::catch_unwind;
use std::sync::{Once, mpsc};
use std::thread;
use std::time::Duration;

use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows::core::BOOL;

use crate::driver;
use crate::error::{Error, Result};
use crate::redirect;
use crate::ui;

// Leave room for the handler to return before Windows' usual five-second limit.
const CLOSE_BUDGET: Duration = Duration::from_secs(4);
static CLEANUP: Once = Once::new();

/// Asks Windows to tell us before the process is taken away.
pub fn watch_for_close() -> Result<()> {
    // SAFETY: the system-ABI callback stays valid for the process lifetime.
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), true) }.map_err(Error::ConsoleHandler)
}

/// Parks the devices, stops the watchdog and releases the console once.
pub fn clean_up() {
    finish_session(
        &CLEANUP,
        || {
            // A plug can complete after the sweep unless shutdown is announced first.
            driver::begin_shutdown();
            redirect::emergency_stop();
        },
        driver::stop_watchdog,
        ui::release_console,
    );
}

fn finish_session(
    once: &Once,
    park: impl FnOnce(),
    restore: impl FnOnce(),
    release_console: impl FnOnce(),
) {
    once.call_once(|| {
        park();
        restore();
        release_console();
    });
}

fn close_from_windows() {
    // Joining the watchdog and waiting for a service are not bounded by Windows'
    // console deadline. A concurrent normal exit waits for the same cleanup.
    let (finished, completion) = mpsc::channel();
    let worker = thread::Builder::new().spawn(move || {
        clean_up();
        // Windows may already have ended the wait.
        let _ = finished.send(());
    });
    if worker.is_ok() {
        let _ = completion.recv_timeout(CLOSE_BUDGET);
    } else {
        // If a worker cannot be started, at least release the devices in place.
        driver::begin_shutdown();
        redirect::emergency_stop();
        ui::release_console();
    }
}

unsafe extern "system" fn on_console_event(event: u32) -> BOOL {
    let ends_the_process = matches!(
        event,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    );
    let interrupts = matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT);

    if !(ends_the_process || interrupts) {
        return BOOL::from(false);
    }

    // Unwinding across the system callback would abort the process.
    let _ = catch_unwind(close_from_windows);

    // Windows ends the process after close, logoff or shutdown. For Ctrl+C and
    // Ctrl+Break, return false so the default handler ends it instead.
    BOOL::from(ends_the_process)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_followed_by_normal_exit_restores_once_after_parking() {
        let once = Once::new();
        let events = std::cell::RefCell::new(Vec::new());
        for _ in 0..2 {
            finish_session(
                &once,
                || events.borrow_mut().push("park"),
                || events.borrow_mut().push("restore"),
                || events.borrow_mut().push("console"),
            );
        }
        assert_eq!(events.into_inner(), ["park", "restore", "console"]);
    }
}
