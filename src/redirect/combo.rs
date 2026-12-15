//! Deciding which keys are part of a pass-through shortcut.
//!
//! `Shift`, `Alt` and `Win` shortcuts stay on the physical keyboard so actions
//! like `Alt+Tab` are not split across devices; `Ctrl` is written into the
//! virtual report so `Ctrl+<key>` reaches applications through the driver.
//!
//! This runs inside the low-level keyboard hook: held modifiers are one bitflag
//! and nothing allocates. Only presses are decided here - a release follows what
//! the virtual keyboard is actually holding.

use crate::hid::{Modifiers, modifier_of};

#[derive(Debug, Default)]
pub struct ComboWatcher {
    held_modifiers: Modifiers,
}

impl ComboWatcher {
    /// Records a modifier going down or up; later presses are judged against what
    /// was recorded here.
    pub fn note(&mut self, usage: u8, pressed: bool) {
        let Some(modifier) = passthrough_modifier_of(usage) else {
            return;
        };

        if pressed {
            self.held_modifiers.insert(modifier);
        } else {
            self.held_modifiers.remove(modifier);
        }
    }

    /// Whether the press being handled belongs to a shortcut.
    ///
    /// `still_held` gets what this watcher believes and answers with the part
    /// Windows agrees is down. It is asked only when something is believed held,
    /// because that belief can be wrong: a modifier released while another
    /// desktop had the keyboard is never seen here.
    pub fn press_belongs_to_shortcut(
        &mut self,
        still_held: impl FnOnce(Modifiers) -> Modifiers,
    ) -> bool {
        if self.held_modifiers.is_empty() {
            return false;
        }

        self.held_modifiers &= still_held(self.held_modifiers);

        !self.held_modifiers.is_empty()
    }

    /// Forgets modifiers held when the redirect was switched off.
    pub fn clear(&mut self) {
        self.held_modifiers = Modifiers::empty();
    }
}

fn passthrough_modifier_of(usage: u8) -> Option<Modifiers> {
    match modifier_of(usage)? {
        Modifiers::LEFT_CTRL | Modifiers::RIGHT_CTRL => None,
        modifier => Some(modifier),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT_CTRL: u8 = 0xE0;
    const LEFT_SHIFT: u8 = 0xE1;
    const LEFT_ALT: u8 = 0xE2;
    const KEY_A: u8 = 0x04;
    const KEY_C: u8 = 0x06;
    fn belongs_to_shortcut(watcher: &mut ComboWatcher) -> bool {
        watcher.press_belongs_to_shortcut(|believed| believed)
    }

    #[test]
    fn a_plain_key_is_redirected() {
        let mut watcher = ComboWatcher::default();
        watcher.note(KEY_A, true);

        assert!(!belongs_to_shortcut(&mut watcher));
    }

    #[test]
    fn a_key_pressed_under_alt_is_left_to_windows() {
        let mut watcher = ComboWatcher::default();
        watcher.note(LEFT_ALT, true);
        watcher.note(KEY_C, true);

        assert!(belongs_to_shortcut(&mut watcher));
    }

    #[test]
    fn ctrl_alone_does_not_hold_back_redirected_keys() {
        let mut watcher = ComboWatcher::default();
        watcher.note(LEFT_CTRL, true);
        watcher.note(KEY_C, true);

        assert!(!belongs_to_shortcut(&mut watcher));
    }

    #[test]
    fn typing_resumes_being_redirected_once_the_last_passthrough_modifier_is_up() {
        let mut watcher = ComboWatcher::default();
        watcher.note(LEFT_SHIFT, true);
        watcher.note(LEFT_ALT, true);
        watcher.note(LEFT_SHIFT, false);

        assert!(belongs_to_shortcut(&mut watcher));

        watcher.note(LEFT_ALT, false);

        assert!(!belongs_to_shortcut(&mut watcher));
    }

    #[test]
    fn a_key_that_is_not_a_modifier_does_not_change_what_is_held() {
        let mut watcher = ComboWatcher::default();
        watcher.note(KEY_A, true);
        watcher.note(KEY_A, false);

        assert!(!belongs_to_shortcut(&mut watcher));
    }

    #[test]
    fn clearing_forgets_modifiers_that_were_never_released() {
        let mut watcher = ComboWatcher::default();
        watcher.note(LEFT_ALT, true);
        watcher.clear();

        assert!(!belongs_to_shortcut(&mut watcher));
    }

    /// The lock screen takes the keyboard away and gives back a modifier that
    /// was never released here.
    #[test]
    fn a_modifier_released_on_another_desktop_stops_holding_the_redirect_back() {
        let mut watcher = ComboWatcher::default();
        watcher.note(LEFT_ALT, true);

        assert!(!watcher.press_belongs_to_shortcut(|_| Modifiers::empty()));
        assert!(!belongs_to_shortcut(&mut watcher));
    }

    #[test]
    fn a_modifier_that_is_still_held_survives_the_reconciliation() {
        let mut watcher = ComboWatcher::default();
        watcher.note(LEFT_SHIFT, true);
        watcher.note(LEFT_ALT, true);

        assert!(watcher.press_belongs_to_shortcut(|_| Modifiers::LEFT_ALT));
        assert_eq!(watcher.held_modifiers, Modifiers::LEFT_ALT);
    }

    /// Windows is only ever asked about what is believed held, because that is
    /// all the intersection can keep.
    #[test]
    fn only_the_modifiers_believed_held_are_asked_about() {
        let mut watcher = ComboWatcher::default();
        watcher.note(LEFT_ALT, true);

        watcher.press_belongs_to_shortcut(|believed| {
            assert_eq!(believed, Modifiers::LEFT_ALT);
            believed
        });
    }

    /// Nothing is asked of Windows on the path every keystroke takes.
    #[test]
    fn the_common_case_never_asks_what_is_really_held() {
        let mut watcher = ComboWatcher::default();
        watcher.note(KEY_A, true);

        assert!(!watcher.press_belongs_to_shortcut(|_| panic!("asked Windows for nothing")));
    }
}
