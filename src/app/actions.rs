//! What each menu entry does.

use std::sync::Arc;

use crate::driver::{self, Step};
use crate::error::Error;
use crate::ui::{self, Tone};

use super::{App, Outcome};

const MOUSE_ON: &str = "Your clicks now go through the Logitech driver";
const MOUSE_OFF: &str = "Mouse buttons work the normal way again";
const KEYBOARD_ON: &str = "Your typing now goes through the Logitech driver";
const KEYBOARD_OFF: &str = "The keyboard works the normal way again";
const NOTHING_REDIRECTED: &str = "Nothing is being redirected";
const STOPPED: &str = "Stopped, your devices work the normal way again";
const RECREATING: &str = "Re-creating the virtual devices";
const DEVICES_BACK: &str = "Devices re-created";
const DEVICES_RESUMED: &str = "Devices re-created, redirection resumed";
const ABOUT_TO_REMOVE: &str = "About to remove the Logitech driver from this computer";
const REMOVE_QUESTION: &str = "Remove the driver?";
const REMOVE_ANSWERS: &str = "Y = yes, N = no";
const NOTHING_REMOVED: &str = "Nothing was removed";
const REMOVING: &str = "Removing the driver";
const REMOVED: &str = "The driver has been removed from this computer";
const STILL_IN_USE: &str = "The driver is still in use";
const START_AGAIN: &str = "Start the program again and remove the driver right away.";
const SESSION_ENDS: &str = "Redirection is off and this session has to end.";
const TRY_AGAIN: &str = "Restart the computer and try again.";

const REMOVAL_NOTES: [&str; 8] = [
    "The virtual keyboard and mouse are unplugged, the driver",
    "services are stopped and the driver package is deleted from",
    "Windows. The computer ends up exactly as it was before the",
    "very first run of this program.",
    "",
    "The computer has to be restarted afterwards: until then",
    "Windows keeps the old driver in memory and this program",
    "cannot work.",
];

const RESTART_TO_FINISH: &str = "Restart the computer to finish";
const STILL_LOADED: &str = "Windows keeps the driver loaded in memory until the next start.";
const RESTART_WARNING: &str = "Windows will force apps to close. Save your work first.";
const RESTART_QUESTION: &str = "Restart the computer now?";
const RESTART_ANSWERS: &str = "Y = yes, N = later";
const RESTARTING: &str = "Windows accepted the restart request";
const CANCEL_RESTART: &str = "Cancel with:  shutdown /a";
const RESTART_FAILED: &str = "The restart could not be started, please restart manually";
const NO_RESTART: &str = "Without a restart the driver cannot be removed completely";

const NO_RESTART_NOTES: [&str; 4] = [
    "Windows keeps the old driver loaded until the computer restarts,",
    "so the removal stays half finished: the driver still answers, but",
    "no virtual keyboard or mouse can be created. Restart when it",
    "suits you and everything is done.",
];

const PENDING_RESTART: &str = "The driver was removed, the computer has not restarted yet";
const PENDING_NOTES: [&str; 3] = [
    "Until the restart, Windows still keeps the old driver in memory",
    "and refuses to create the virtual keyboard and mouse, so there",
    "is nothing this program can do right now.",
];

const PRESS_ANY_KEY: &str = "Press any key to close this window.";
const PRESS_ANY_KEY_TO_RETURN: &str = "Press any key to go back to the menu.";

impl App {
    pub(super) fn toggle_mouse(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let (tone, message) = if engine.toggle_mouse() {
            (Tone::Done, MOUSE_ON)
        } else {
            (Tone::Muted, MOUSE_OFF)
        };
        self.screen.set_status(tone, message);
    }

    pub(super) fn toggle_keyboard(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let (tone, message) = if engine.toggle_keyboard() {
            (Tone::Done, KEYBOARD_ON)
        } else {
            (Tone::Muted, KEYBOARD_OFF)
        };
        self.screen.set_status(tone, message);
    }

    pub(super) fn stop_everything(&mut self) {
        let Some(engine) = self.engine.as_ref() else {
            return;
        };
        let state = engine.snapshot();
        if !state.mouse_enabled && !state.keyboard_enabled {
            self.screen.set_status(Tone::Muted, NOTHING_REDIRECTED);
            return;
        }
        engine.stop();
        self.screen.set_status(Tone::Done, STOPPED);
    }

    pub(super) fn recreate_devices(&mut self) {
        let Some(driver) = self.driver.clone() else {
            return;
        };
        let (was_mouse_enabled, was_keyboard_enabled) = match self.engine.as_ref() {
            Some(engine) => {
                let state = engine.snapshot();
                engine.stop();
                (state.mouse_enabled, state.keyboard_enabled)
            }
            None => (false, false),
        };

        self.screen.reset_screen();
        self.screen.print_status(Tone::Working, RECREATING);
        let screen = &self.screen;
        let result = driver.recreate_virtual_devices(|step: Step| {
            screen.print_status(Tone::Working, step);
        });

        match result {
            Ok(()) => self.resume_redirects(was_mouse_enabled, was_keyboard_enabled),
            Err(error) => {
                let message = error.to_string();
                self.screen.print_status(Tone::Failure, &message);
                self.wait_for_menu();
                self.screen.set_status(Tone::Warning, message);
            }
        }
        ui::discard_pending_keys();
    }

    fn resume_redirects(&mut self, was_mouse_enabled: bool, was_keyboard_enabled: bool) {
        if let Some(engine) = self.engine.as_ref() {
            if was_mouse_enabled {
                engine.set_mouse(true);
            }
            if was_keyboard_enabled {
                engine.set_keyboard(true);
            }
        }
        let message = if was_mouse_enabled || was_keyboard_enabled {
            DEVICES_RESUMED
        } else {
            DEVICES_BACK
        };
        self.screen.set_status(Tone::Done, message);
    }

    pub(super) fn remove_driver(&mut self) -> Option<Outcome> {
        if !self.confirm_removal() {
            self.screen.set_status(Tone::Muted, NOTHING_REMOVED);
            ui::discard_pending_keys();
            return None;
        }

        self.screen.reset_screen();
        self.screen.print_status(Tone::Working, REMOVING);

        if let Some(engine) = self.engine.take() {
            engine.release_driver();
        }

        let result = match self.driver.take() {
            Some(driver) => {
                let Ok(driver) = Arc::try_unwrap(driver) else {
                    self.screen.print_status(Tone::Failure, STILL_IN_USE);
                    self.screen.print_hint(START_AGAIN);
                    self.wait_for_close();
                    return Some(Outcome::Failed);
                };
                driver.remove()
            }
            _ => driver::force_uninstall(),
        };

        match result {
            Ok(()) => Some(self.finish_removal()),
            Err(error) => Some(self.removal_failed(&error)),
        }
    }

    fn confirm_removal(&mut self) -> bool {
        self.screen.reset_screen();
        self.screen.print_status(Tone::Warning, ABOUT_TO_REMOVE);
        self.screen.print_blank();
        for note in REMOVAL_NOTES {
            self.screen.print_hint(note);
        }
        self.screen.print_blank();
        self.screen.print_prompt(REMOVE_QUESTION, REMOVE_ANSWERS);
        ui::confirm()
    }

    fn removal_failed(&mut self, reason: &Error) -> Outcome {
        self.screen.print_status(Tone::Failure, reason);
        self.screen.print_blank();
        self.screen.print_hint(TRY_AGAIN);
        self.screen.print_blank();
        self.screen.print_status(Tone::Warning, SESSION_ENDS);
        self.wait_for_close();
        Outcome::Failed
    }

    fn finish_removal(&mut self) -> Outcome {
        self.screen.print_blank();
        self.screen.print_status(Tone::Done, REMOVED);
        if let Err(error) = driver::mark_restart_pending() {
            self.screen.print_status(
                Tone::Warning,
                format_args!("Could not save the pending restart: {error}"),
            );
        }
        self.screen.print_blank();
        self.screen.print_status(Tone::Warning, RESTART_TO_FINISH);
        self.screen.print_hint(STILL_LOADED);
        self.screen.print_blank();
        self.offer_restart();
        self.wait_for_close();
        Outcome::RestartRequired
    }

    pub(super) fn offer_restart_from_last_session(&mut self) -> Outcome {
        self.screen.reset_screen();
        self.screen.print_status(Tone::Warning, PENDING_RESTART);
        self.screen.print_blank();
        for note in PENDING_NOTES {
            self.screen.print_hint(note);
        }
        self.screen.print_blank();
        self.offer_restart();
        self.wait_for_close();
        Outcome::RestartRequired
    }

    fn offer_restart(&mut self) {
        self.screen.print_status(Tone::Warning, RESTART_WARNING);
        self.screen.print_prompt(RESTART_QUESTION, RESTART_ANSWERS);
        let yes = ui::confirm();
        self.screen.print_blank();
        if yes {
            self.start_restart();
            return;
        }
        self.screen.print_status(Tone::Warning, NO_RESTART);
        for note in NO_RESTART_NOTES {
            self.screen.print_hint(note);
        }
    }

    fn start_restart(&mut self) {
        if driver::request_restart() {
            self.screen.print_status(Tone::Done, RESTARTING);
            self.screen.print_hint(CANCEL_RESTART);
        } else {
            self.screen.print_status(Tone::Warning, RESTART_FAILED);
        }
    }

    fn wait_for_close(&self) {
        self.screen.print_blank();
        self.screen.print_hint(PRESS_ANY_KEY);
        ui::wait_for_any_key();
    }

    fn wait_for_menu(&self) {
        self.screen.print_blank();
        self.screen.print_hint(PRESS_ANY_KEY_TO_RETURN);
        ui::wait_for_any_key();
    }
}
