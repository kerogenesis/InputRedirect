//! Turning real input into virtual input.

mod combo;
mod echo;
mod hook;

use std::hint::cold_path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use crate::driver::{Driver, RepeatError};
use crate::error::{Error, Result};
use crate::hid::{KeyboardReport, Modifiers, MouseButtons, MouseReport, ScanCode, modifier_of};
use combo::ComboWatcher;
use echo::EchoFilter;

pub use hook::{ButtonEvent, KeyEvent};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub keystrokes: u64,
    pub clicks: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EngineSnapshot {
    pub keyboard_enabled: bool,
    pub mouse_enabled: bool,
    pub stats: Stats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Swallow,
    PassThrough,
}

struct RedirectState {
    driver: Option<Arc<Driver>>,
    keyboard_enabled: bool,
    mouse_enabled: bool,
    keyboard: KeyboardReport,
    buttons: MouseButtons,
    echo: EchoFilter,
    combo: ComboWatcher,
    stats: Stats,
}

static STATE: OnceLock<Mutex<RedirectState>> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);
static KEYBOARD_ENABLED: AtomicBool = AtomicBool::new(false);
static MOUSE_ENABLED: AtomicBool = AtomicBool::new(false);

fn lock_state() -> Option<MutexGuard<'static, RedirectState>> {
    let lock = STATE.get()?;
    Some(lock.lock().unwrap_or_else(PoisonError::into_inner))
}

pub struct Engine {
    hooks: hook::HookThread,
}

impl Engine {
    pub fn install(driver: Arc<Driver>) -> Result<Self> {
        if INSTALLED.swap(true, Ordering::SeqCst) {
            return Err(Error::Hook(
                "the redirect engine is already installed".to_owned(),
            ));
        }
        let fresh = RedirectState {
            driver: Some(driver),
            keyboard_enabled: false,
            mouse_enabled: false,
            keyboard: KeyboardReport::EMPTY,
            buttons: MouseButtons::empty(),
            echo: EchoFilter::default(),
            combo: ComboWatcher::default(),
            stats: Stats::default(),
        };
        KEYBOARD_ENABLED.store(false, Ordering::Release);
        MOUSE_ENABLED.store(false, Ordering::Release);
        match lock_state() {
            Some(mut existing) => *existing = fresh,
            None => {
                let _ = STATE.set(Mutex::new(fresh));
            }
        }
        match hook::HookThread::spawn() {
            Ok(hooks) => Ok(Self { hooks }),
            Err(error) => {
                INSTALLED.store(false, Ordering::SeqCst);
                Err(error)
            }
        }
    }

    pub fn set_keyboard(&self, enabled: bool) {
        let driver = self
            .update(|shared| apply_keyboard(shared, enabled))
            .flatten();
        release_keyboard_waiting(driver);
    }

    pub fn set_mouse(&self, enabled: bool) {
        let driver = self.update(|shared| apply_mouse(shared, enabled)).flatten();
        release_mouse_waiting(driver);
    }

    pub fn toggle_keyboard(&self) -> bool {
        let (enabled, driver) = self
            .update(|shared| {
                let enabled = !shared.keyboard_enabled;
                (enabled, apply_keyboard(shared, enabled))
            })
            .unwrap_or((false, None));
        release_keyboard_waiting(driver);
        enabled
    }

    pub fn toggle_mouse(&self) -> bool {
        let (enabled, driver) = self
            .update(|shared| {
                let enabled = !shared.mouse_enabled;
                (enabled, apply_mouse(shared, enabled))
            })
            .unwrap_or((false, None));
        release_mouse_waiting(driver);
        enabled
    }

    #[must_use]
    pub fn snapshot(&self) -> EngineSnapshot {
        self.read(|shared| EngineSnapshot {
            keyboard_enabled: shared.keyboard_enabled,
            mouse_enabled: shared.mouse_enabled,
            stats: shared.stats,
        })
        .unwrap_or_default()
    }

    pub fn stop(&self) {
        self.set_keyboard(false);
        self.set_mouse(false);
    }

    pub fn release_driver(&self) {
        self.stop();
        let _ = self.update(|shared| shared.driver = None);
    }

    fn read<T>(&self, reader: impl FnOnce(&RedirectState) -> T) -> Option<T> {
        lock_state().map(|shared| reader(&shared))
    }

    fn update<T>(&self, updater: impl FnOnce(&mut RedirectState) -> T) -> Option<T> {
        lock_state().map(|mut shared| updater(&mut shared))
    }
}

fn apply_keyboard(shared: &mut RedirectState, enabled: bool) -> Option<Arc<Driver>> {
    shared.keyboard_enabled = enabled;
    KEYBOARD_ENABLED.store(enabled, Ordering::Release);
    if enabled {
        return None;
    }
    shared.keyboard.clear();
    shared.combo.clear();
    shared.echo.clear_keys();
    shared.driver.clone()
}

fn apply_mouse(shared: &mut RedirectState, enabled: bool) -> Option<Arc<Driver>> {
    shared.mouse_enabled = enabled;
    MOUSE_ENABLED.store(enabled, Ordering::Release);
    if enabled {
        return None;
    }
    shared.buttons = MouseButtons::empty();
    shared.echo.clear_buttons();
    shared.driver.clone()
}

fn release_keyboard_waiting(driver: Option<Arc<Driver>>) {
    if let Some(driver) = driver {
        let _ = driver.release_keyboard_waiting();
    }
}

fn release_mouse_waiting(driver: Option<Arc<Driver>>) {
    if let Some(driver) = driver {
        let _ = driver.release_mouse_waiting();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
        self.hooks.stop();
        INSTALLED.store(false, Ordering::SeqCst);
    }
}

pub fn emergency_stop() {
    let driver = {
        let Some(mut shared) = lock_state() else {
            return;
        };
        shared.keyboard_enabled = false;
        shared.mouse_enabled = false;
        KEYBOARD_ENABLED.store(false, Ordering::Release);
        MOUSE_ENABLED.store(false, Ordering::Release);
        shared.keyboard.clear();
        shared.buttons = MouseButtons::empty();
        shared.combo.clear();
        shared.echo.clear();
        shared.driver.take()
    };
    if let Some(driver) = driver {
        driver.park();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOutcome {
    Pass,
    Swallow,
    Repeat(KeyboardReport),
    Send(KeyboardReport),
}

fn ctrl_modifier(usage: u8) -> Option<Modifiers> {
    match modifier_of(usage)? {
        modifier @ (Modifiers::LEFT_CTRL | Modifiers::RIGHT_CTRL) => Some(modifier),
        _ => None,
    }
}

fn decide_key(
    shared: &mut RedirectState,
    usage: u8,
    pressed: bool,
    still_held: impl FnOnce(Modifiers) -> Modifiers,
) -> KeyOutcome {
    if shared.echo.take_key(usage, pressed) {
        return KeyOutcome::Pass;
    }

    shared.combo.note(usage, pressed);

    if let Some(ctrl) = ctrl_modifier(usage) {
        let mut report = shared.keyboard;
        if pressed {
            // Swallow physical auto-repeat while Ctrl is already held so we never pulse
            // Ctrl off and back on while the user holds it for a shortcut.
            if report.holds_modifier(ctrl) {
                return KeyOutcome::Swallow;
            }
            if shared.combo.press_belongs_to_shortcut(still_held) {
                return KeyOutcome::Pass;
            }
            report.press_modifier(ctrl);
            return KeyOutcome::Send(report);
        }
        if report.holds_modifier(ctrl) {
            report.release_modifier(ctrl);
            return KeyOutcome::Send(report);
        }
        return KeyOutcome::Pass;
    }

    if modifier_of(usage).is_some() {
        return KeyOutcome::Pass;
    }

    let mut report = shared.keyboard;
    if pressed {
        if shared.combo.press_belongs_to_shortcut(still_held) || !report.press(usage) {
            return KeyOutcome::Pass;
        }
    } else if report.holds(usage) {
        report.release(usage);
    } else {
        return KeyOutcome::Pass;
    }

    if pressed && report == shared.keyboard {
        return KeyOutcome::Repeat(report);
    }

    KeyOutcome::Send(report)
}

fn commit_key(shared: &mut RedirectState, report: KeyboardReport, usage: u8, pressed: bool) {
    shared.keyboard = report;
    shared.echo.expect_key(usage, pressed);
    if pressed {
        shared.stats.keystrokes += 1;
    }
}

fn apply_repeat_result(
    shared: &mut RedirectState,
    usage: u8,
    release_report: KeyboardReport,
    result: std::result::Result<(), RepeatError>,
) -> Decision {
    match result {
        Ok(()) => {
            shared.echo.expect_key(usage, false);
            shared.echo.expect_key(usage, true);
            shared.stats.keystrokes += 1;
            Decision::Swallow
        }
        Err(RepeatError::ReleasedBeforeFailure) => {
            cold_path();
            shared.keyboard = release_report;
            shared.echo.expect_key(usage, false);
            Decision::PassThrough
        }
        Err(RepeatError::NothingSent) => {
            cold_path();
            Decision::PassThrough
        }
    }
}

fn on_key(event: KeyEvent) -> Decision {
    if !KEYBOARD_ENABLED.load(Ordering::Acquire) {
        return Decision::PassThrough;
    }
    let Some(usage) = ScanCode::new(event.scan_code, event.extended).hid_usage() else {
        return Decision::PassThrough;
    };
    let Some(mut shared) = lock_state() else {
        return Decision::PassThrough;
    };
    if !shared.keyboard_enabled || shared.driver.is_none() {
        return Decision::PassThrough;
    }

    match decide_key(&mut shared, usage, event.pressed, hook::still_held) {
        KeyOutcome::Pass => Decision::PassThrough,
        KeyOutcome::Swallow => Decision::Swallow,
        KeyOutcome::Repeat(report) => {
            let mut release_report = report;
            release_report.release(usage);
            let Some(driver) = shared.driver.as_deref() else {
                return Decision::PassThrough;
            };
            let result = driver.send_keyboard_repeat(release_report, report);
            apply_repeat_result(&mut shared, usage, release_report, result)
        }
        KeyOutcome::Send(report) => {
            let Some(driver) = shared.driver.as_deref() else {
                return Decision::PassThrough;
            };
            if driver.send_keyboard(report).is_err() {
                cold_path();
                return Decision::PassThrough;
            }
            commit_key(&mut shared, report, usage, event.pressed);
            Decision::Swallow
        }
    }
}

fn decide_button(shared: &mut RedirectState, event: ButtonEvent) -> Option<MouseButtons> {
    if shared.echo.take_button(event.button, event.pressed) {
        return None;
    }
    let mut buttons = shared.buttons;
    if event.pressed {
        buttons.insert(event.button);
    } else if buttons.contains(event.button) {
        buttons.remove(event.button);
    } else {
        return None;
    }
    Some(buttons)
}

fn commit_button(shared: &mut RedirectState, buttons: MouseButtons, event: ButtonEvent) {
    shared.buttons = buttons;
    shared.echo.expect_button(event.button, event.pressed);
    if event.pressed {
        shared.stats.clicks += 1;
    }
}

fn on_button(event: ButtonEvent) -> Decision {
    if !MOUSE_ENABLED.load(Ordering::Acquire) {
        return Decision::PassThrough;
    }
    let Some(mut shared) = lock_state() else {
        return Decision::PassThrough;
    };
    if !shared.mouse_enabled || shared.driver.is_none() {
        return Decision::PassThrough;
    }
    let Some(buttons) = decide_button(&mut shared, event) else {
        return Decision::PassThrough;
    };
    let Some(driver) = shared.driver.as_deref() else {
        return Decision::PassThrough;
    };
    if driver.send_mouse(MouseReport::buttons(buttons)).is_err() {
        cold_path();
        return Decision::PassThrough;
    }
    commit_button(&mut shared, buttons, event);
    Decision::Swallow
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: u8 = 0x04;
    const KEY_B: u8 = 0x05;
    const LEFT_CTRL: u8 = 0xE0;
    const RIGHT_CTRL: u8 = 0xE4;
    const LEFT_ALT: u8 = 0xE2;
    const KEY_F1: u8 = 0x3A;

    fn session() -> RedirectState {
        RedirectState {
            driver: None,
            keyboard_enabled: true,
            mouse_enabled: true,
            keyboard: KeyboardReport::EMPTY,
            buttons: MouseButtons::empty(),
            echo: EchoFilter::default(),
            combo: ComboWatcher::default(),
            stats: Stats::default(),
        }
    }

    fn nothing_held(_believed: Modifiers) -> Modifiers {
        Modifiers::empty()
    }

    fn press(shared: &mut RedirectState, usage: u8, pressed: bool) -> KeyOutcome {
        let outcome = decide_key(shared, usage, pressed, nothing_held);
        if let KeyOutcome::Send(report) = outcome {
            commit_key(shared, report, usage, pressed);
        }
        outcome
    }

    fn echo_of(shared: &mut RedirectState, usage: u8, pressed: bool) -> KeyOutcome {
        decide_key(shared, usage, pressed, nothing_held)
    }

    fn click(
        shared: &mut RedirectState,
        button: MouseButtons,
        pressed: bool,
    ) -> Option<MouseButtons> {
        let event = ButtonEvent { button, pressed };
        let decided = decide_button(shared, event);
        if let Some(buttons) = decided {
            commit_button(shared, buttons, event);
        }
        decided
    }

    #[test]
    fn an_ordinary_key_is_sent_and_its_release_lets_it_go() {
        let mut shared = session();
        let KeyOutcome::Send(down) = press(&mut shared, KEY_A, true) else {
            panic!("the press should have been sent");
        };
        assert!(down.holds(KEY_A));
        echo_of(&mut shared, KEY_A, true);
        let KeyOutcome::Send(up) = press(&mut shared, KEY_A, false) else {
            panic!("the release should have been sent");
        };
        assert!(!up.holds(KEY_A));
    }

    #[test]
    fn our_own_echo_is_let_through_rather_than_sent_again() {
        let mut shared = session();
        press(&mut shared, KEY_A, true);
        assert_eq!(echo_of(&mut shared, KEY_A, true), KeyOutcome::Pass);
    }

    #[test]
    fn a_key_held_while_a_passthrough_modifier_is_tapped_is_still_released_on_the_device() {
        let mut shared = session();
        press(&mut shared, KEY_A, true);
        echo_of(&mut shared, KEY_A, true);
        press(&mut shared, LEFT_ALT, true);
        assert_eq!(
            decide_key(&mut shared, KEY_A, true, |_| Modifiers::LEFT_ALT),
            KeyOutcome::Pass,
            "a repeat under a pass-through modifier belongs to the shortcut"
        );
        press(&mut shared, LEFT_ALT, false);
        let KeyOutcome::Send(up) = press(&mut shared, KEY_A, false) else {
            panic!("the release must reach the virtual keyboard, or the key stays down");
        };
        assert!(!up.holds(KEY_A));
    }

    #[test]
    fn the_release_of_a_key_the_device_never_pressed_goes_to_windows() {
        let mut shared = session();
        assert_eq!(press(&mut shared, KEY_B, false), KeyOutcome::Pass);
    }

    #[test]
    fn a_repeat_of_a_held_key_returns_repeat_outcome() {
        let mut shared = session();
        press(&mut shared, KEY_A, true);
        echo_of(&mut shared, KEY_A, true);
        assert!(matches!(
            press(&mut shared, KEY_A, true),
            KeyOutcome::Repeat(_)
        ));
    }

    #[test]
    fn non_ctrl_modifiers_are_always_left_to_windows() {
        assert_eq!(press(&mut session(), LEFT_ALT, true), KeyOutcome::Pass);
        assert_eq!(press(&mut session(), LEFT_ALT, false), KeyOutcome::Pass);
    }

    #[test]
    fn ctrl_with_a_key_is_redirected_in_the_modifier_byte() {
        let mut shared = session();

        let KeyOutcome::Send(ctrl_down) = press(&mut shared, LEFT_CTRL, true) else {
            panic!("Ctrl press should be sent");
        };
        assert_eq!(ctrl_down.to_bytes()[0], Modifiers::LEFT_CTRL.bits());
        assert_eq!(echo_of(&mut shared, LEFT_CTRL, true), KeyOutcome::Pass);

        let KeyOutcome::Send(combo_down) = press(&mut shared, KEY_F1, true) else {
            panic!("F1 under Ctrl should be sent");
        };
        assert_eq!(combo_down.to_bytes()[0], Modifiers::LEFT_CTRL.bits());
        assert_eq!(combo_down.to_bytes()[2], KEY_F1);
        assert_eq!(echo_of(&mut shared, KEY_F1, true), KeyOutcome::Pass);

        let KeyOutcome::Send(key_up) = press(&mut shared, KEY_F1, false) else {
            panic!("F1 release should be sent");
        };
        assert_eq!(key_up.to_bytes()[0], Modifiers::LEFT_CTRL.bits());
        assert!(!key_up.holds(KEY_F1));

        let KeyOutcome::Send(ctrl_up) = press(&mut shared, LEFT_CTRL, false) else {
            panic!("Ctrl release should be sent");
        };
        assert_eq!(ctrl_up, KeyboardReport::EMPTY);
    }

    #[test]
    fn holding_ctrl_swallows_repeats_without_pulsing_the_modifier() {
        let mut shared = session();
        assert!(matches!(
            press(&mut shared, LEFT_CTRL, true),
            KeyOutcome::Send(_)
        ));
        assert_eq!(echo_of(&mut shared, LEFT_CTRL, true), KeyOutcome::Pass);
        assert_eq!(press(&mut shared, LEFT_CTRL, true), KeyOutcome::Swallow);
    }

    #[test]
    fn ctrl_under_a_passthrough_modifier_passes_through_and_still_releases_if_held() {
        let mut shared = session();
        press(&mut shared, LEFT_ALT, true);
        assert_eq!(
            decide_key(&mut shared, LEFT_CTRL, true, |_| Modifiers::LEFT_ALT),
            KeyOutcome::Pass
        );
        assert_eq!(press(&mut shared, LEFT_CTRL, false), KeyOutcome::Pass);
        press(&mut shared, LEFT_ALT, false);

        assert!(matches!(
            press(&mut shared, RIGHT_CTRL, true),
            KeyOutcome::Send(_)
        ));
        assert_eq!(echo_of(&mut shared, RIGHT_CTRL, true), KeyOutcome::Pass);
        press(&mut shared, LEFT_ALT, true);
        let KeyOutcome::Send(released) = press(&mut shared, RIGHT_CTRL, false) else {
            panic!("held virtual Ctrl must still release even while Alt is down");
        };
        assert!(!released.holds_modifier(Modifiers::RIGHT_CTRL));
    }

    #[test]
    fn the_seventh_key_and_its_release_both_go_to_windows() {
        let mut shared = session();
        for usage in 0x04..0x0A {
            let KeyOutcome::Send(_) = press(&mut shared, usage, true) else {
                panic!("{usage:#04X} should have been sent");
            };
            echo_of(&mut shared, usage, true);
        }
        let seventh = 0x0A;
        assert_eq!(press(&mut shared, seventh, true), KeyOutcome::Pass);
        assert_eq!(press(&mut shared, seventh, false), KeyOutcome::Pass);
    }

    #[test]
    fn a_click_is_sent_and_its_release_lets_the_button_go() {
        let mut shared = session();
        assert_eq!(
            click(&mut shared, MouseButtons::LEFT, true),
            Some(MouseButtons::LEFT)
        );
        click(&mut shared, MouseButtons::LEFT, true);
        assert_eq!(
            click(&mut shared, MouseButtons::LEFT, false),
            Some(MouseButtons::empty())
        );
    }

    #[test]
    fn the_release_of_a_button_the_device_never_pressed_goes_to_windows() {
        let mut shared = session();
        assert_eq!(click(&mut shared, MouseButtons::LEFT, false), None);
    }

    #[test]
    fn releasing_one_button_leaves_the_others_held() {
        let mut shared = session();
        click(&mut shared, MouseButtons::LEFT, true);
        click(&mut shared, MouseButtons::LEFT, true);
        click(&mut shared, MouseButtons::RIGHT, true);
        click(&mut shared, MouseButtons::RIGHT, true);
        assert_eq!(
            click(&mut shared, MouseButtons::LEFT, false),
            Some(MouseButtons::RIGHT)
        );
    }

    #[test]
    fn the_counters_follow_what_the_devices_were_told() {
        let mut shared = session();
        press(&mut shared, KEY_A, true);
        echo_of(&mut shared, KEY_A, true);
        press(&mut shared, KEY_A, false);
        click(&mut shared, MouseButtons::LEFT, true);
        assert_eq!(shared.stats.keystrokes, 1);
        assert_eq!(shared.stats.clicks, 1);
    }

    #[test]
    fn enabled_flags_follow_keyboard_and_mouse_switches() {
        let mut shared = session();
        let _ = apply_keyboard(&mut shared, true);
        assert!(KEYBOARD_ENABLED.load(Ordering::Acquire));
        let _ = apply_keyboard(&mut shared, false);
        assert!(!KEYBOARD_ENABLED.load(Ordering::Acquire));

        let _ = apply_mouse(&mut shared, true);
        assert!(MOUSE_ENABLED.load(Ordering::Acquire));
        let _ = apply_mouse(&mut shared, false);
        assert!(!MOUSE_ENABLED.load(Ordering::Acquire));
    }

    #[test]
    fn a_failed_repeat_after_release_updates_held_keys_and_expects_release_echo() {
        let mut shared = session();
        let KeyOutcome::Send(down) = press(&mut shared, KEY_A, true) else {
            panic!("the press should have been sent");
        };
        echo_of(&mut shared, KEY_A, true);

        let mut release_report = down;
        release_report.release(KEY_A);

        assert_eq!(
            apply_repeat_result(
                &mut shared,
                KEY_A,
                release_report,
                Err(RepeatError::NothingSent),
            ),
            Decision::PassThrough
        );
        assert!(shared.keyboard.holds(KEY_A));
        assert!(!shared.echo.take_key(KEY_A, false));
        assert_eq!(shared.stats.keystrokes, 1);

        assert_eq!(
            apply_repeat_result(
                &mut shared,
                KEY_A,
                release_report,
                Err(RepeatError::ReleasedBeforeFailure),
            ),
            Decision::PassThrough
        );
        assert!(!shared.keyboard.holds(KEY_A));
        assert!(shared.echo.take_key(KEY_A, false));
        assert!(!shared.echo.take_key(KEY_A, true));
        assert_eq!(shared.stats.keystrokes, 1);
    }

    struct Keyboard {
        held: [bool; 256],
    }

    impl Keyboard {
        fn new() -> Self {
            Self { held: [false; 256] }
        }

        fn modifiers(&self) -> Modifiers {
            let mut held = Modifiers::empty();
            for usage in 0..=u8::MAX {
                if self.held[usize::from(usage)]
                    && let Some(modifier) = modifier_of(usage)
                {
                    held.insert(modifier);
                }
            }
            held
        }

        fn keys_down(&self) -> impl Iterator<Item = u8> + '_ {
            (0..=u8::MAX).filter(|usage| self.held[usize::from(*usage)])
        }
    }

    fn hook_event(shared: &mut RedirectState, keyboard: &Keyboard, usage: u8, pressed: bool) {
        let live = keyboard.modifiers();
        let outcome = decide_key(shared, usage, pressed, |believed| believed & live);
        if let KeyOutcome::Send(report) = outcome {
            commit_key(shared, report, usage, pressed);
            assert_eq!(
                decide_key(shared, usage, pressed, |believed| believed & live),
                KeyOutcome::Pass,
                "our own echo must be let through"
            );
        }
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % bound
        }
    }

    const ALPHABET: [u8; 12] = [
        0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0xE0, 0xE4, 0xE1, 0xE5,
    ];

    #[test]
    fn no_stream_of_keys_can_leave_one_held_on_the_device() {
        for seed in 0..256 {
            let mut rng = Rng(seed);
            let mut shared = session();
            let mut keyboard = Keyboard::new();
            for _ in 0..400 {
                let usage = ALPHABET[rng.below(ALPHABET.len() as u64) as usize];
                let pressed = rng.below(3) != 0;
                keyboard.held[usize::from(usage)] = pressed;
                hook_event(&mut shared, &keyboard, usage, pressed);
                for held in 0..=u8::MAX {
                    assert!(
                        !shared.keyboard.holds(held) || keyboard.held[usize::from(held)],
                        "seed {seed}: the device holds {held:#04X} and the user does not"
                    );
                }
                assert!(
                    !shared.keyboard.holds_modifier(Modifiers::LEFT_CTRL)
                        || keyboard.held[usize::from(LEFT_CTRL)],
                    "seed {seed}: left ctrl stayed held on the virtual keyboard"
                );
                assert!(
                    !shared.keyboard.holds_modifier(Modifiers::RIGHT_CTRL)
                        || keyboard.held[usize::from(RIGHT_CTRL)],
                    "seed {seed}: right ctrl stayed held on the virtual keyboard"
                );
                assert!(
                    !shared.keyboard.modifiers().intersects(
                        Modifiers::all() ^ (Modifiers::LEFT_CTRL | Modifiers::RIGHT_CTRL)
                    ),
                    "seed {seed}: a non-ctrl modifier leaked into the virtual keyboard"
                );
            }
            let down: Vec<u8> = keyboard.keys_down().collect();
            for usage in down.iter().copied().filter(|u| modifier_of(*u).is_some()) {
                keyboard.held[usize::from(usage)] = false;
                hook_event(&mut shared, &keyboard, usage, false);
            }
            for usage in down.iter().copied().filter(|u| modifier_of(*u).is_none()) {
                keyboard.held[usize::from(usage)] = false;
                hook_event(&mut shared, &keyboard, usage, false);
            }
            assert_eq!(
                shared.keyboard,
                KeyboardReport::EMPTY,
                "seed {seed}: a key was left held on the virtual keyboard"
            );
        }
    }
}
