//! Capturing the next key combination pressed, for setting the hotkey
//! by pressing it.
//!
//! While a capture runs, every key pressed is swallowed (it reaches no
//! target and never the hotkey's [`Switcher`](crate::Switcher), so the
//! current hotkey can't switch focus) and recorded in press order. Once
//! every key pressed during the capture is up again, the combination is
//! done. Keys already held when it started pass as usual, so their
//! releases (say, the Enter that ran `nioxctl hotkey capture`) never end
//! it or count. A key swallowed when a capture is cancelled keeps being
//! swallowed until it's released, so no target or the switcher sees a
//! release without its press.
//!
//! Only keyboard keys count: buttons (`BTN_*`, which touchpads emit for
//! every touch) pass through untouched.

use std::collections::BTreeSet;

use crate::event::{EV_KEY, InputEvent, KEY_DOWN, KEY_REPEAT, KEY_UP};

/// The most keys one capture records. Later presses are swallowed but not
/// recorded.
pub const MAX_CAPTURED_KEYS: usize = 8;

/// `BTN_MISC`..`KEY_OK`: mouse, joystick, gamepad, digitizer, and wheel
/// buttons.
const BUTTONS: std::ops::Range<u16> = 0x100..0x160;
/// `BTN_TRIGGER_HAPPY1`..=`BTN_TRIGGER_HAPPY40`.
const TRIGGER_HAPPY: std::ops::RangeInclusive<u16> = 0x2c0..=0x2e7;

/// What to do with an event, as decided by [`HotkeyCapture::process`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Captured {
    /// Not the capture's: handle it as usual.
    Pass,
    /// The capture's: drop it.
    Swallow,
    /// The capture's, and it finished the combination: drop it, and
    /// report these keys, in the order they were pressed.
    Done(Vec<u16>),
}

/// See the module docs.
#[derive(Debug, Clone, Default)]
pub struct HotkeyCapture {
    running: bool,
    /// Keys pressed during this capture, in press order, without repeats.
    pressed: Vec<u16>,
    /// Keys pressed during this capture that are still down.
    down: BTreeSet<u16>,
    /// Keys pressed during a cancelled capture that are still down.
    stale: BTreeSet<u16>,
}

impl HotkeyCapture {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts capturing. Does nothing to a capture already running.
    pub fn start(&mut self) {
        if !self.running {
            self.running = true;
            self.pressed.clear();
        }
    }

    /// Stops capturing without a result.
    pub fn cancel(&mut self) {
        self.running = false;
        self.pressed.clear();
        self.stale.append(&mut self.down);
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Decides what to do with one event.
    pub fn process(&mut self, ev: &InputEvent) -> Captured {
        if ev.kind != EV_KEY || BUTTONS.contains(&ev.code) || TRIGGER_HAPPY.contains(&ev.code) {
            return Captured::Pass;
        }
        let held = self.down.contains(&ev.code) || self.stale.contains(&ev.code);
        match ev.value {
            KEY_DOWN | KEY_REPEAT if held => Captured::Swallow,
            KEY_DOWN if self.running => {
                self.down.insert(ev.code);
                if self.pressed.len() < MAX_CAPTURED_KEYS && !self.pressed.contains(&ev.code) {
                    self.pressed.push(ev.code);
                }
                Captured::Swallow
            }
            KEY_UP if self.stale.remove(&ev.code) => Captured::Swallow,
            KEY_UP if self.down.remove(&ev.code) => {
                if self.running && self.down.is_empty() {
                    self.running = false;
                    Captured::Done(std::mem::take(&mut self.pressed))
                } else {
                    Captured::Swallow
                }
            }
            _ => Captured::Pass,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EV_MSC;

    const META: u16 = 125;
    const GRAVE: u16 = 41;
    const ENTER: u16 = 28;
    const A: u16 = 30;
    const BTN_TOUCH: u16 = 0x14a;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent::key(code, value)
    }

    fn running() -> HotkeyCapture {
        let mut c = HotkeyCapture::new();
        c.start();
        c
    }

    #[test]
    fn idle_passes_everything() {
        let mut c = HotkeyCapture::new();
        for ev in [key(A, KEY_DOWN), key(A, KEY_REPEAT), key(A, KEY_UP)] {
            assert_eq!(c.process(&ev), Captured::Pass);
        }
    }

    #[test]
    fn records_a_combination_in_press_order() {
        let mut c = running();
        assert_eq!(c.process(&key(META, KEY_DOWN)), Captured::Swallow);
        assert_eq!(c.process(&key(META, KEY_REPEAT)), Captured::Swallow);
        assert_eq!(c.process(&key(GRAVE, KEY_DOWN)), Captured::Swallow);
        // Released in the other order: done once both are up.
        assert_eq!(c.process(&key(META, KEY_UP)), Captured::Swallow);
        assert_eq!(
            c.process(&key(GRAVE, KEY_UP)),
            Captured::Done(vec![META, GRAVE])
        );
        assert!(!c.is_running());
        assert_eq!(c.process(&key(META, KEY_DOWN)), Captured::Pass);
    }

    #[test]
    fn a_single_key() {
        let mut c = running();
        assert_eq!(c.process(&key(A, KEY_DOWN)), Captured::Swallow);
        assert_eq!(c.process(&key(A, KEY_UP)), Captured::Done(vec![A]));
    }

    #[test]
    fn keys_held_at_the_start_pass() {
        let mut c = running();
        // Enter was down before the capture: its release isn't the end.
        assert_eq!(c.process(&key(ENTER, KEY_REPEAT)), Captured::Pass);
        assert_eq!(c.process(&key(ENTER, KEY_UP)), Captured::Pass);
        assert!(c.is_running());
        assert_eq!(c.process(&key(A, KEY_DOWN)), Captured::Swallow);
        assert_eq!(c.process(&key(A, KEY_UP)), Captured::Done(vec![A]));
    }

    #[test]
    fn a_key_pressed_again_while_held_is_one_key() {
        // The same key on a second keyboard.
        let mut c = running();
        c.process(&key(A, KEY_DOWN));
        assert_eq!(c.process(&key(A, KEY_DOWN)), Captured::Swallow);
        assert_eq!(c.process(&key(A, KEY_UP)), Captured::Done(vec![A]));
    }

    #[test]
    fn records_at_most_max_keys() {
        let mut c = running();
        let codes: Vec<u16> = (2..2 + MAX_CAPTURED_KEYS as u16 + 2).collect();
        for &code in &codes {
            assert_eq!(c.process(&key(code, KEY_DOWN)), Captured::Swallow);
        }
        for &code in &codes[..codes.len() - 1] {
            assert_eq!(c.process(&key(code, KEY_UP)), Captured::Swallow);
        }
        assert_eq!(
            c.process(&key(codes[codes.len() - 1], KEY_UP)),
            Captured::Done(codes[..MAX_CAPTURED_KEYS].to_vec())
        );
    }

    #[test]
    fn buttons_and_other_events_pass() {
        let mut c = running();
        assert_eq!(c.process(&key(BTN_TOUCH, KEY_DOWN)), Captured::Pass);
        assert_eq!(c.process(&key(0x110, KEY_DOWN)), Captured::Pass);
        assert_eq!(c.process(&key(0x2c0, KEY_DOWN)), Captured::Pass);
        assert_eq!(
            c.process(&InputEvent::new(EV_MSC, 4, 0x70004)),
            Captured::Pass
        );
        // KEY_OK and up are keys again.
        assert_eq!(c.process(&key(0x160, KEY_DOWN)), Captured::Swallow);
        assert!(c.is_running());
    }

    #[test]
    fn cancelling_keeps_swallowing_keys_still_down() {
        let mut c = running();
        c.process(&key(META, KEY_DOWN));
        c.cancel();
        assert_eq!(c.process(&key(META, KEY_REPEAT)), Captured::Swallow);
        assert_eq!(c.process(&key(A, KEY_DOWN)), Captured::Pass);
        assert_eq!(c.process(&key(META, KEY_UP)), Captured::Swallow);
        assert_eq!(c.process(&key(META, KEY_DOWN)), Captured::Pass);
    }

    #[test]
    fn a_new_capture_after_a_cancel_starts_empty() {
        let mut c = running();
        c.process(&key(META, KEY_DOWN));
        c.cancel();
        c.start();
        // META belongs to the old capture: still swallowed, but it neither
        // counts nor holds the new one open.
        assert_eq!(c.process(&key(META, KEY_REPEAT)), Captured::Swallow);
        c.process(&key(A, KEY_DOWN));
        assert_eq!(c.process(&key(A, KEY_UP)), Captured::Done(vec![A]));
        assert_eq!(c.process(&key(META, KEY_UP)), Captured::Swallow);
        assert_eq!(c.process(&key(META, KEY_DOWN)), Captured::Pass);
    }
}
