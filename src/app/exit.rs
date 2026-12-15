//! Leaving the machine the way it was found, however the program ends.
//!
//! Quitting from the menu unwinds properly and every destructor runs. Closing
//! the window does not: Windows sends a control event and then terminates the
//! process, so the cleanup has to happen inside the handler, in the few
//! seconds granted before that.
//!
//! Which control event it is decides what the handler answers, and the two
//! cases are opposites. After a close, a logoff or a shutdown the process is
//! taken away whatever we say. After Ctrl+C or Ctrl+Break it is not: there the
//! answer is what decides whether the process ends at all.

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

/// Switches the redirects off, parks the virtual devices and gives the console
/// back. Safe to call from any thread and any number of times.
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

/// Windows calls this on a thread of its own while the window is closing.
///
/// The answer is not the same for every event. Windows ends the process itself
/// after a close, a logoff or a shutdown, so saying "handled" there only means
/// "the cleanup is done". Ctrl+C and Ctrl+Break are different: saying "handled"
/// is exactly what stops the default handler from ending the process, and the
/// program would then carry on with its devices unplugged and its driver given
/// away - showing a menu that no longer does anything, and refusing to stop.
unsafe extern "system" fn on_console_event(event: u32) -> BOOL {
    let ends_the_process = matches!(
        event,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    );
    let interrupts = matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT);

    if !(ends_the_process || interrupts) {
        return BOOL::from(false);
    }

    // A panic here would abort the process on the spot and undo the very thing
    // this handler exists for.
    let _ = catch_unwind(close_from_windows);

    // False for an interrupt, so the default handler takes the process away as
    // the user asked.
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
