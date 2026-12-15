//! Drawing the screen.
//!
//! Once the driver is up the console becomes a single screen that is redrawn
//! in place, so the window never fills up with repeated copies of the status.
//! The commentary is one line that gets replaced, not a log that grows.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fmt::{Display, Write as _};

use super::console;
use super::theme::{self, Tone};
use crate::driver::ConnectionState;

/// Everything the status block and the menu need to know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dashboard {
    pub mouse_redirect: bool,
    pub keyboard_redirect: bool,
    pub driver_connection: ConnectionState,
    pub virtual_keyboard: bool,
    pub virtual_mouse: bool,
    pub keystrokes: u64,
    pub clicks: u64,
}

impl Dashboard {
    fn devices_ready(self) -> bool {
        self.virtual_keyboard && self.virtual_mouse
    }
}

/// Owns what the console currently shows.
#[derive(Default)]
pub struct Screen {
    message: Option<(Tone, Cow<'static, str>)>,
    /// Tracks the last drawn frame so message changes still refresh even if `last_dashboard` matches.
    shown: RefCell<Option<String>>,
    last_dashboard: Cell<Option<Dashboard>>,
    scratch: RefCell<String>,
}

impl Screen {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the line under the menu. There is only ever one.
    pub fn set_status(&mut self, tone: Tone, message: impl Into<Cow<'static, str>>) {
        self.message = Some((tone, message.into()));
        self.last_dashboard.set(None);
    }

    /// The title block. Every full-screen step starts with it.
    pub fn print_banner(&self) {
        self.forget_what_is_shown();
        console::write_text(theme::BLANK);
        console::write_text(&theme::title(theme::TITLE));
        console::write_text(&theme::hint(theme::SUBTITLE));
        console::write_text(theme::BLANK);
    }

    /// Clears the window and puts the banner back at the top, ready for a step
    /// that takes over the screen for a moment.
    pub fn reset_screen(&self) {
        console::show_cursor(false);
        console::write_frame(theme::ERASE_BELOW);
        self.print_banner();
    }

    /// A line that scrolls past, used while something is being set up.
    pub fn print_status(&self, tone: Tone, message: impl Display) {
        self.forget_what_is_shown();
        let mut line = self.scratch.borrow_mut();
        line.clear();
        theme::write_line(&mut line, tone, message);
        console::write_text(&line);
    }

    pub fn print_hint(&self, text: &str) {
        self.forget_what_is_shown();
        console::write_text(&theme::hint(text));
    }

    pub fn print_blank(&self) {
        self.forget_what_is_shown();
        console::write_text(theme::BLANK);
    }

    /// Asks a question and leaves the cursor after it.
    pub fn print_prompt(&self, question: &str, answers: &str) {
        self.forget_what_is_shown();
        console::write_text(&theme::question(question, answers));
        console::show_cursor(true);
    }

    /// Redraws the whole screen from the top of the window.
    ///
    /// The loop comes back twice a second only to refresh the counters, and
    /// most of those visits change nothing. Writing the same frame again would
    /// give the console a chance to flicker for no reason.
    pub fn draw(&self, dashboard: Dashboard) {
        self.sync_frame(dashboard, |frame| {
            console::show_cursor(false);
            console::write_frame(frame);
            console::show_cursor(true);
        });
    }

    fn sync_frame(&self, dashboard: Dashboard, mut present: impl FnMut(&str)) {
        if self.last_dashboard.get() == Some(dashboard) && self.shown.borrow().is_some() {
            return;
        }

        let mut next = self.scratch.borrow_mut();
        self.write_frame(&mut next, dashboard);

        let unchanged = self.shown.borrow().as_deref() == Some(next.as_str());
        if !unchanged {
            present(&next);
            let mut shown = self.shown.borrow_mut();
            match shown.as_mut() {
                Some(previous) => previous.clone_from(&next),
                None => *shown = Some(next.clone()),
            }
        }
        self.last_dashboard.set(Some(dashboard));
    }

    /// Anything written outside `draw` moves the cursor, so what is remembered
    /// no longer describes the window.
    fn forget_what_is_shown(&self) {
        self.shown.replace(None);
        self.last_dashboard.set(None);
    }

    /// The frame as text. Keeping this apart from writing it is what lets the
    /// tests below check the layout without a console.
    #[cfg(test)]
    fn frame(&self, dashboard: Dashboard) -> String {
        let mut frame = String::with_capacity(2048);
        self.write_frame(&mut frame, dashboard);
        frame
    }

    fn write_frame(&self, frame: &mut String, dashboard: Dashboard) {
        frame.clear();
        if frame.capacity() < 2048 {
            frame.reserve(2048 - frame.capacity());
        }

        frame.push_str(theme::ERASE_BELOW);
        frame.push_str(theme::BLANK);
        theme::write_title(frame, theme::TITLE);
        theme::write_hint(frame, theme::SUBTITLE);
        frame.push_str(theme::BLANK);
        write_status(frame, dashboard);
        write_menu(frame, dashboard);
        frame.push_str(theme::BLANK);
        self.write_message_line(frame);
        frame.push_str("   Your choice: ");
    }

    fn write_message_line(&self, out: &mut String) {
        match &self.message {
            Some((tone, message)) => {
                let _ = write!(out, "   {}{message}{}\r\n", tone.color(), theme::RESET);
            }
            None => out.push_str(theme::BLANK),
        }
    }
}

fn write_status(out: &mut String, dashboard: Dashboard) {
    out.push_str(theme::RULE_LINE);

    write_redirect_field(out, "Mouse buttons", dashboard.mouse_redirect);
    write_redirect_field(out, "Keyboard", dashboard.keyboard_redirect);

    let connected = dashboard.driver_connection == ConnectionState::Open;
    let color = if connected && dashboard.devices_ready() {
        theme::GREEN
    } else {
        theme::YELLOW
    };
    let state = match dashboard.driver_connection {
        ConnectionState::Open => "connected",
        ConnectionState::Busy => "busy",
        ConnectionState::Closed => "disconnected",
    };
    let suffix = match (dashboard.virtual_keyboard, dashboard.virtual_mouse) {
        (true, true) => "",
        (true, false) => ", virtual mouse missing",
        (false, true) => ", virtual keyboard missing",
        (false, false) => ", virtual devices missing",
    };
    theme::write_field_args(out, "Driver", format_args!("{state}{suffix}"), color);

    theme::write_field_args(
        out,
        "Sent through driver",
        format_args!(
            "{} keystrokes, {} clicks",
            dashboard.keystrokes, dashboard.clicks
        ),
        theme::DIM,
    );
    out.push_str(theme::RULE_LINE);
}

/// A redirect is either running or it is not, and the colour says which.
fn write_redirect_field(out: &mut String, label: &str, redirected: bool) {
    let (value, color) = if redirected {
        ("redirected", theme::GREEN)
    } else {
        ("normal", theme::DIM)
    };

    theme::write_field(out, label, value, color);
}

fn write_menu(out: &mut String, dashboard: Dashboard) {
    out.push_str(theme::BLANK);

    theme::write_switch(
        out,
        '1',
        "redirect mouse / touchpad",
        dashboard.mouse_redirect,
    );
    theme::write_switch(out, '2', "redirect keyboard", dashboard.keyboard_redirect);
    theme::write_action(out, '3', "stop everything");
    theme::write_action(out, '4', "re-create virtual devices");
    theme::write_action(out, 'R', "remove driver");
    theme::write_action(out, 'Q', "quit");

    out.push_str(theme::BLANK);
    for note in NOTES {
        theme::write_hint(out, note);
    }
}

/// The four things worth knowing that the menu itself cannot say.
const NOTES: [&str; 4] = [
    "1 and 2 switch their own redirect on and off.",
    "Pointer movement and the wheel are never touched, only the buttons.",
    "Combinations with Shift, Alt or Win are left to the real keyboard.",
    "Closing this window switches everything back to normal.",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> Dashboard {
        Dashboard {
            mouse_redirect: true,
            keyboard_redirect: false,
            driver_connection: ConnectionState::Open,
            virtual_keyboard: true,
            virtual_mouse: true,
            keystrokes: 12,
            clicks: 3,
        }
    }

    fn line_with<'a>(frame: &'a str, needle: &str) -> &'a str {
        frame
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("a line containing {needle}"))
    }

    #[test]
    fn a_frame_starts_by_erasing_the_previous_one() {
        let frame = Screen::new().frame(running());

        assert!(frame.starts_with(theme::ERASE_BELOW));
        assert!(frame.contains(theme::TITLE));
    }

    #[test]
    fn the_frame_ends_where_the_user_is_expected_to_answer() {
        let frame = Screen::new().frame(running());

        assert!(frame.ends_with("   Your choice: "));
    }

    #[test]
    fn every_menu_key_is_on_the_screen() {
        let frame = Screen::new().frame(running());

        for (key, label) in [
            ("[1]", "redirect mouse / touchpad"),
            ("[2]", "redirect keyboard"),
            ("[3]", "stop everything"),
            ("[4]", "re-create virtual devices"),
            ("[R]", "remove driver"),
            ("[Q]", "quit"),
        ] {
            assert!(line_with(&frame, key).contains(label), "{key}");
        }
    }

    #[test]
    fn the_switch_that_is_on_is_the_one_that_is_green() {
        let frame = Screen::new().frame(running());

        let mouse = line_with(&frame, "[1]");
        let keyboard = line_with(&frame, "[2]");

        assert!(mouse.contains(theme::GREEN) && mouse.contains("on"));
        assert!(!keyboard.contains(theme::GREEN) && keyboard.contains("off"));
    }

    #[test]
    fn the_status_block_repeats_what_the_switches_say() {
        let frame = Screen::new().frame(running());

        assert!(line_with(&frame, "Mouse buttons").contains("redirected"));
        assert!(line_with(&frame, "Keyboard ").contains("normal"));
        assert!(frame.contains("12 keystrokes, 3 clicks"));
    }

    #[test]
    fn a_driver_without_its_devices_says_which_one_is_missing() {
        let half_there = Dashboard {
            driver_connection: ConnectionState::Open,
            virtual_keyboard: true,
            ..Dashboard::default()
        };

        let frame = Screen::new().frame(half_there);
        let driver = line_with(&frame, "Driver");

        assert!(driver.contains("connected, virtual mouse missing"));
        assert!(driver.contains(theme::YELLOW));
    }

    #[test]
    fn a_closed_connection_is_never_shown_as_fine() {
        let frame = Screen::new().frame(Dashboard::default());
        let driver = line_with(&frame, "Driver");

        assert!(driver.contains("disconnected, virtual devices missing"));
        assert!(!driver.contains(theme::GREEN));
    }

    #[test]
    fn a_busy_driver_keeps_its_devices_and_is_not_reported_as_disconnected() {
        let frame = Screen::new().frame(Dashboard {
            driver_connection: ConnectionState::Busy,
            ..running()
        });
        let driver = line_with(&frame, "Driver");

        assert!(driver.contains("busy"));
        assert!(!driver.contains("missing"));
        assert!(!driver.contains("disconnected"));
        assert!(driver.contains(theme::YELLOW));
    }

    #[test]
    fn the_message_is_replaced_rather_than_piled_up() {
        let mut screen = Screen::new();

        screen.set_status(Tone::Done, "first");
        screen.set_status(Tone::Warning, "second");
        let frame = screen.frame(running());

        assert!(!frame.contains("first"));
        assert!(line_with(&frame, "second").contains(theme::YELLOW));
    }

    #[test]
    fn a_screen_without_a_message_keeps_the_line_free() {
        let quiet = Screen::new().frame(running());

        let mut screen = Screen::new();
        screen.set_status(Tone::Done, "something happened");
        let spoken = screen.frame(running());

        // The only difference is the one line above the prompt.
        assert!(quiet.len() < spoken.len());
        assert!(quiet.ends_with("\r\n   Your choice: "));
    }

    #[test]
    fn a_dashboard_that_did_not_move_produces_the_very_same_frame() {
        let screen = Screen::new();

        assert_eq!(screen.frame(running()), screen.frame(running()));
    }

    #[test]
    fn one_more_keystroke_is_a_different_frame() {
        let screen = Screen::new();

        let busier = Dashboard {
            keystrokes: running().keystrokes + 1,
            ..running()
        };

        assert_ne!(screen.frame(running()), screen.frame(busier));
    }

    #[test]
    fn a_line_printed_outside_the_frame_forces_the_next_draw() {
        let screen = Screen::new();
        screen.shown.replace(Some("whatever was there".to_owned()));

        screen.forget_what_is_shown();

        assert!(screen.shown.borrow().is_none());
        assert!(screen.last_dashboard.get().is_none());
    }

    #[test]
    fn unchanged_dashboard_skips_redraw_until_message_or_reset() {
        let mut screen = Screen::new();
        let mut draws = 0;

        screen.sync_frame(running(), |_| draws += 1);
        screen.sync_frame(running(), |_| draws += 1);
        assert_eq!(draws, 1);

        screen.set_status(Tone::Done, "updated");
        screen.sync_frame(running(), |_| draws += 1);
        assert_eq!(draws, 2);

        screen.forget_what_is_shown();
        screen.sync_frame(running(), |_| draws += 1);
        assert_eq!(draws, 3);
    }
}
