//! Playing evdev frames on macOS as Quartz events, NKMS's way (see
//! ARCHITECTURE.md, "macOS client").
//!
//! Everything here but the posting is platform-independent, so it's
//! tested on Linux: [`Translator`] turns frames into plain [`Action`]s,
//! and [`DisplayBounds`] clamps the pointer to the displays. Only
//! [`QuartzPlayback`], which posts the actions, is macOS-only.

mod keymap;
#[cfg(target_os = "macos")]
mod post;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use crate::class::DeviceClass;
use crate::event::{EV_KEY, EV_REL, InputEvent, KEY_DOWN, KEY_REPEAT, KEY_UP};
use crate::held::HeldKeys;

pub use keymap::{kvk, modifier};
#[cfg(target_os = "macos")]
pub use post::{QuartzError, QuartzPlayback};

const BTN_LEFT: u16 = 0x110;
/// The last mouse button played: `BTN_LEFT` through `BTN_TASK` are Quartz
/// buttons 0 to 7.
const BTN_TASK: u16 = 0x117;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;

/// Lines scrolled per wheel detent, as NKMS has it (about 50 points).
pub const LINES_PER_DETENT: i32 = 5;

/// Quartz's modifier flags (`CGEventFlags` bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers(u64);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const SHIFT: Self = Self(0x0002_0000);
    pub const CONTROL: Self = Self(0x0004_0000);
    pub const ALTERNATE: Self = Self(0x0008_0000);
    pub const COMMAND: Self = Self(0x0010_0000);

    pub const fn bits(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// A Quartz mouse button number: 0 is left, 1 right, 2 and up the others
/// (`code - BTN_LEFT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MouseButton(pub u8);

impl MouseButton {
    pub const LEFT: Self = Self(0);
    pub const RIGHT: Self = Self(1);
}

/// One Quartz event to post. Each carries the modifier flags held when it
/// happens, set explicitly on the event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A modifier pressed or released: a `FlagsChanged` event for `key`
    /// (a `kVK`) carrying the flags now held.
    Modifier { key: u16, flags: Modifiers },
    /// A key down or up. An autorepeat is another key down, without
    /// `kCGKeyboardEventAutorepeat` (apps drop repeats that set it).
    Key {
        key: u16,
        down: bool,
        flags: Modifiers,
    },
    /// A button down or up at the pointer, with its click count
    /// (`kCGMouseEventClickState`). A release repeats its press's count.
    Button {
        button: MouseButton,
        down: bool,
        clicks: i64,
        flags: Modifiers,
    },
    /// Move the pointer by this much, clamped to the displays: a
    /// `MouseMoved`, or a `*MouseDragged` for `drag` while it's held.
    Move {
        dx: i32,
        dy: i32,
        drag: Option<MouseButton>,
        flags: Modifiers,
    },
    /// Scroll by lines, positive up and right as on evdev: wheel 1
    /// vertical, wheel 2 horizontal.
    Scroll {
        vertical: i32,
        horizontal: i32,
        flags: Modifiers,
    },
}

/// The last press of one button, for counting clicks.
#[derive(Debug, Clone, Copy)]
struct Press {
    at: Instant,
    clicks: i64,
}

/// Turns one host's frames, per [`DeviceClass`], into Quartz [`Action`]s.
///
/// - Keys go through NKMS's evdev→`kVK` map ([`kvk`], [`modifier`]), with
///   Alt as Command and Meta as Option. Keys with no `kVK` (media keys)
///   are dropped, as in NKMS. Modifiers become `FlagsChanged` events
///   carrying the flags of every modifier held, and their repeats are
///   dropped.
/// - `BTN_LEFT` through `BTN_TASK` are mouse buttons. A press within
///   the double-click interval of the same button's last press counts
///   one more click.
/// - Motion is summed over a frame and played once at its end, or before
///   a button lands, so the click is where the motion put the pointer.
/// - `REL_WHEEL` and `REL_HWHEEL` scroll [`LINES_PER_DETENT`] lines a
///   detent, summed per frame. The `_HI_RES` axes are ignored, so a
///   scroll isn't counted twice.
/// - Absolute classes play nothing: the host makes a client ready only
///   once it has acknowledged every class, so they're accepted and their
///   frames discarded.
///
/// It tracks what each class holds, so removing a class's device
/// releases what that class held ([`Translator::release`]).
#[derive(Debug)]
pub struct Translator {
    double_click: Duration,
    held: BTreeMap<DeviceClass, HeldKeys>,
    /// The evdev codes of the modifiers held.
    modifiers: BTreeSet<u16>,
    buttons: BTreeSet<MouseButton>,
    presses: BTreeMap<MouseButton, Press>,
    dx: i32,
    dy: i32,
    wheel: i32,
    hwheel: i32,
}

impl Translator {
    /// `double_click` is the system's double-click interval
    /// (`NSEvent.doubleClickInterval`).
    pub fn new(double_click: Duration) -> Self {
        Self {
            double_click,
            held: BTreeMap::new(),
            modifiers: BTreeSet::new(),
            buttons: BTreeSet::new(),
            presses: BTreeMap::new(),
            dx: 0,
            dy: 0,
            wheel: 0,
            hwheel: 0,
        }
    }

    pub fn set_double_click(&mut self, interval: Duration) {
        self.double_click = interval;
    }

    /// The modifier flags held.
    pub fn flags(&self) -> Modifiers {
        self.modifiers
            .iter()
            .filter_map(|&code| modifier(code))
            .fold(Modifiers::NONE, |acc, (_, flag)| acc.union(flag))
    }

    /// Appends the actions for one frame into `class`'s device.
    pub fn play(
        &mut self,
        class: DeviceClass,
        frame: &[InputEvent],
        now: Instant,
        out: &mut Vec<Action>,
    ) {
        if matches!(class, DeviceClass::Absolute(_)) {
            return;
        }
        for ev in frame {
            match ev.kind {
                EV_KEY => {
                    if self.held.entry(class).or_default().filter(ev) {
                        self.key(ev.code, ev.value, now, out);
                    }
                }
                EV_REL => self.rel(ev.code, ev.value),
                _ => {}
            }
        }
        self.flush(out);
    }

    /// Appends releases for everything `class` holds, for when its device
    /// goes away.
    pub fn release(&mut self, class: DeviceClass, now: Instant, out: &mut Vec<Action>) {
        let Some(mut held) = self.held.remove(&class) else {
            return;
        };
        for ev in held.release_all() {
            self.key(ev.code, ev.value, now, out);
        }
        self.flush(out);
    }

    /// Appends releases for everything every class holds.
    pub fn release_all(&mut self, now: Instant, out: &mut Vec<Action>) {
        let classes: Vec<_> = self.held.keys().copied().collect();
        for class in classes {
            self.release(class, now, out);
        }
    }

    fn key(&mut self, code: u16, value: i32, now: Instant, out: &mut Vec<Action>) {
        if (BTN_LEFT..=BTN_TASK).contains(&code) {
            if value != KEY_REPEAT {
                self.flush(out);
                // In range, so it fits.
                let button = MouseButton((code - BTN_LEFT) as u8);
                self.button(button, value != KEY_UP, now, out);
            }
            return;
        }
        if let Some((key, _)) = modifier(code) {
            let changed = match value {
                KEY_DOWN => self.modifiers.insert(code),
                KEY_UP => self.modifiers.remove(&code),
                _ => false,
            };
            if changed {
                out.push(Action::Modifier {
                    key,
                    flags: self.flags(),
                });
            }
            return;
        }
        if let Some(key) = kvk(code) {
            out.push(Action::Key {
                key,
                down: value != KEY_UP,
                flags: self.flags(),
            });
        }
    }

    fn button(&mut self, button: MouseButton, down: bool, now: Instant, out: &mut Vec<Action>) {
        let clicks = if down {
            self.buttons.insert(button);
            let clicks = match self.presses.get(&button) {
                Some(p) if now.saturating_duration_since(p.at) <= self.double_click => p.clicks + 1,
                _ => 1,
            };
            self.presses.insert(button, Press { at: now, clicks });
            clicks
        } else {
            self.buttons.remove(&button);
            self.presses.get(&button).map_or(1, |p| p.clicks)
        };
        out.push(Action::Button {
            button,
            down,
            clicks,
            flags: self.flags(),
        });
    }

    fn rel(&mut self, code: u16, value: i32) {
        let axis = match code {
            REL_X => &mut self.dx,
            REL_Y => &mut self.dy,
            REL_WHEEL => &mut self.wheel,
            REL_HWHEEL => &mut self.hwheel,
            _ => return,
        };
        *axis = axis.saturating_add(value);
    }

    /// Appends the motion and scrolling summed so far.
    fn flush(&mut self, out: &mut Vec<Action>) {
        let flags = self.flags();
        if self.dx != 0 || self.dy != 0 {
            out.push(Action::Move {
                dx: std::mem::take(&mut self.dx),
                dy: std::mem::take(&mut self.dy),
                drag: self.drag_button(),
                flags,
            });
        }
        if self.wheel != 0 || self.hwheel != 0 {
            out.push(Action::Scroll {
                vertical: std::mem::take(&mut self.wheel).saturating_mul(LINES_PER_DETENT),
                horizontal: std::mem::take(&mut self.hwheel).saturating_mul(LINES_PER_DETENT),
                flags,
            });
        }
    }

    /// The button motion drags: left, else right, else the lowest held.
    fn drag_button(&self) -> Option<MouseButton> {
        [MouseButton::LEFT, MouseButton::RIGHT]
            .into_iter()
            .find(|b| self.buttons.contains(b))
            .or_else(|| self.buttons.first().copied())
    }
}

/// A rectangle of global display coordinates, its edges inclusive.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Rect {
    /// The bounding box of displays given as (x, y, width, height), or
    /// `None` for none.
    pub fn bounding(displays: impl IntoIterator<Item = (f64, f64, f64, f64)>) -> Option<Self> {
        displays
            .into_iter()
            .map(|(x, y, w, h)| Self {
                min_x: x,
                min_y: y,
                max_x: x + w - 1.0,
                max_y: y + h - 1.0,
            })
            .reduce(|a, b| Self {
                min_x: a.min_x.min(b.min_x),
                min_y: a.min_y.min(b.min_y),
                max_x: a.max_x.max(b.max_x),
                max_y: a.max_y.max(b.max_y),
            })
    }

    pub fn contains(&self, x: f64, y: f64) -> bool {
        (self.min_x..=self.max_x).contains(&x) && (self.min_y..=self.max_y).contains(&y)
    }

    pub fn clamp(&self, x: f64, y: f64) -> (f64, f64) {
        (
            x.clamp(self.min_x, self.max_x),
            y.clamp(self.min_y, self.max_y),
        )
    }
}

/// The least time between two reads of the display layout.
pub const BOUNDS_REREAD_INTERVAL: Duration = Duration::from_millis(500);

/// The active displays' bounding box, which the pointer is clamped to.
///
/// The display reconfiguration callback never fires in a command-line
/// process, so the box is re-read only when a motion target falls
/// outside it, at most once per [`BOUNDS_REREAD_INTERVAL`]: normal motion
/// costs nothing, and a display plugged in or moved works once the
/// pointer pushes toward it.
#[derive(Debug, Clone, Copy)]
pub struct DisplayBounds {
    rect: Rect,
    read_at: Instant,
}

impl DisplayBounds {
    pub fn new(rect: Rect, now: Instant) -> Self {
        Self { rect, read_at: now }
    }

    pub fn rect(&self) -> Rect {
        self.rect
    }

    /// Clamps a motion target to the displays, first re-reading them with
    /// `read` if it falls outside and they weren't read too recently.
    pub fn clamp(
        &mut self,
        x: f64,
        y: f64,
        now: Instant,
        read: impl FnOnce() -> Rect,
    ) -> (f64, f64) {
        if !self.rect.contains(x, y)
            && now.saturating_duration_since(self.read_at) >= BOUNDS_REREAD_INTERVAL
        {
            self.rect = read();
            self.read_at = now;
        }
        self.rect.clamp(x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::EV_MSC;

    use DeviceClass::{Keyboard, Pointer};

    const KEY_A: u16 = 30;
    const KEY_LEFTSHIFT: u16 = 42;
    const KEY_RIGHTSHIFT: u16 = 54;
    const KEY_LEFTALT: u16 = 56;
    const KEY_LEFTMETA: u16 = 125;
    const KEY_MUTE: u16 = 113;
    const KEY_VOLUMEUP: u16 = 115;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;
    const BTN_TOUCH: u16 = 0x14a;
    const REL_WHEEL_HI_RES: u16 = 0x0b;
    const REL_HWHEEL_HI_RES: u16 = 0x0c;
    const KVK_A: u16 = 0;
    const KVK_SHIFT: u16 = 56;
    const KVK_RIGHT_SHIFT: u16 = 60;
    const KVK_COMMAND: u16 = 55;
    const KVK_OPTION: u16 = 58;

    const DOUBLE_CLICK: Duration = Duration::from_millis(500);

    fn down(code: u16) -> InputEvent {
        InputEvent::key(code, KEY_DOWN)
    }
    fn up(code: u16) -> InputEvent {
        InputEvent::key(code, KEY_UP)
    }
    fn repeat(code: u16) -> InputEvent {
        InputEvent::key(code, KEY_REPEAT)
    }
    fn rel(code: u16, value: i32) -> InputEvent {
        InputEvent::new(EV_REL, code, value)
    }

    struct Rig {
        t: Translator,
        start: Instant,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                t: Translator::new(DOUBLE_CLICK),
                start: Instant::now(),
            }
        }

        fn play_at(&mut self, ms: u64, class: DeviceClass, frame: &[InputEvent]) -> Vec<Action> {
            let mut out = Vec::new();
            let now = self.start + Duration::from_millis(ms);
            self.t.play(class, frame, now, &mut out);
            out
        }

        fn keys(&mut self, frame: &[InputEvent]) -> Vec<Action> {
            self.play_at(0, Keyboard, frame)
        }

        fn pointer(&mut self, ms: u64, frame: &[InputEvent]) -> Vec<Action> {
            self.play_at(ms, Pointer, frame)
        }
    }

    fn key(key: u16, down: bool, flags: Modifiers) -> Action {
        Action::Key { key, down, flags }
    }

    fn button(b: u8, down: bool, clicks: i64) -> Action {
        Action::Button {
            button: MouseButton(b),
            down,
            clicks,
            flags: Modifiers::NONE,
        }
    }

    fn moved(dx: i32, dy: i32, drag: Option<u8>) -> Action {
        Action::Move {
            dx,
            dy,
            drag: drag.map(MouseButton),
            flags: Modifiers::NONE,
        }
    }

    #[test]
    fn keys_map_to_kvk() {
        let mut r = Rig::new();
        assert_eq!(
            r.keys(&[down(KEY_A), up(KEY_A)]),
            [
                key(KVK_A, true, Modifiers::NONE),
                key(KVK_A, false, Modifiers::NONE)
            ]
        );
    }

    #[test]
    fn modifiers_are_flags_changed_with_every_key_carrying_flags() {
        let mut r = Rig::new();
        let shift = Modifiers::SHIFT;
        assert_eq!(
            r.keys(&[
                down(KEY_LEFTSHIFT),
                down(KEY_A),
                up(KEY_A),
                up(KEY_LEFTSHIFT)
            ]),
            [
                Action::Modifier {
                    key: KVK_SHIFT,
                    flags: shift
                },
                key(KVK_A, true, shift),
                key(KVK_A, false, shift),
                Action::Modifier {
                    key: KVK_SHIFT,
                    flags: Modifiers::NONE
                },
            ]
        );
    }

    #[test]
    fn a_flag_stays_while_either_side_holds_it() {
        let mut r = Rig::new();
        r.keys(&[down(KEY_LEFTSHIFT), down(KEY_RIGHTSHIFT)]);
        assert_eq!(
            r.keys(&[up(KEY_LEFTSHIFT)]),
            [Action::Modifier {
                key: KVK_SHIFT,
                flags: Modifiers::SHIFT
            }]
        );
        assert_eq!(
            r.keys(&[up(KEY_RIGHTSHIFT)]),
            [Action::Modifier {
                key: KVK_RIGHT_SHIFT,
                flags: Modifiers::NONE
            }]
        );
    }

    #[test]
    fn alt_is_command_and_meta_is_option() {
        let mut r = Rig::new();
        let both = Modifiers::COMMAND.union(Modifiers::ALTERNATE);
        assert_eq!(
            r.keys(&[down(KEY_LEFTALT), down(KEY_LEFTMETA), down(KEY_A)]),
            [
                Action::Modifier {
                    key: KVK_COMMAND,
                    flags: Modifiers::COMMAND
                },
                Action::Modifier {
                    key: KVK_OPTION,
                    flags: both
                },
                key(KVK_A, true, both),
            ]
        );
    }

    #[test]
    fn repeats_play_as_key_downs_but_modifier_repeats_are_dropped() {
        let mut r = Rig::new();
        r.keys(&[down(KEY_LEFTSHIFT), down(KEY_A)]);
        assert_eq!(
            r.keys(&[repeat(KEY_LEFTSHIFT), repeat(KEY_A), repeat(KEY_A)]),
            [
                key(KVK_A, true, Modifiers::SHIFT),
                key(KVK_A, true, Modifiers::SHIFT)
            ]
        );
    }

    #[test]
    fn keys_without_a_kvk_are_dropped() {
        let mut r = Rig::new();
        assert!(
            r.keys(&[down(KEY_MUTE), down(KEY_VOLUMEUP), up(KEY_VOLUMEUP)])
                .is_empty()
        );
        assert!(r.pointer(0, &[down(BTN_TOUCH)]).is_empty());
        assert!(
            r.keys(&[InputEvent::new(EV_MSC, 4, 0x70004)]).is_empty(),
            "MSC_SCAN"
        );
    }

    #[test]
    fn clicks_count_within_the_double_click_interval() {
        let mut r = Rig::new();
        let click = [down(BTN_LEFT), up(BTN_LEFT)];
        assert_eq!(
            r.pointer(0, &click),
            [button(0, true, 1), button(0, false, 1)]
        );
        assert_eq!(
            r.pointer(300, &click),
            [button(0, true, 2), button(0, false, 2)]
        );
        // Measured from the last press.
        assert_eq!(
            r.pointer(800, &click),
            [button(0, true, 3), button(0, false, 3)]
        );
        // Too late: a single click again.
        assert_eq!(
            r.pointer(1301, &click),
            [button(0, true, 1), button(0, false, 1)]
        );
        // Each button counts its own.
        assert_eq!(
            r.pointer(1400, &[down(BTN_RIGHT), up(BTN_RIGHT)]),
            [button(1, true, 1), button(1, false, 1)]
        );
        assert_eq!(
            r.pointer(1500, &click),
            [button(0, true, 2), button(0, false, 2)]
        );
    }

    #[test]
    fn a_release_repeats_its_press_count_and_button_repeats_are_dropped() {
        let mut r = Rig::new();
        r.pointer(0, &[down(BTN_LEFT), up(BTN_LEFT)]);
        r.pointer(100, &[down(BTN_LEFT)]);
        assert!(r.pointer(200, &[repeat(BTN_LEFT)]).is_empty());
        // Released long after: still the press's count.
        assert_eq!(r.pointer(5000, &[up(BTN_LEFT)]), [button(0, false, 2)]);
    }

    #[test]
    fn motion_is_summed_per_frame() {
        let mut r = Rig::new();
        assert_eq!(
            r.pointer(0, &[rel(REL_X, 3), rel(REL_Y, -2), rel(REL_X, 4)]),
            [moved(7, -2, None)]
        );
        assert!(r.pointer(0, &[rel(REL_X, 3), rel(REL_X, -3)]).is_empty());
    }

    #[test]
    fn motion_is_flushed_before_a_button_lands() {
        let mut r = Rig::new();
        assert_eq!(
            r.pointer(0, &[rel(REL_X, 5), down(BTN_LEFT), rel(REL_X, 2)]),
            [moved(5, 0, None), button(0, true, 1), moved(2, 0, Some(0))]
        );
        assert_eq!(
            r.pointer(10, &[rel(REL_Y, 1), up(BTN_LEFT)]),
            [moved(0, 1, Some(0)), button(0, false, 1)]
        );
    }

    #[test]
    fn drags_prefer_left_then_right_then_the_lowest_other() {
        let mut r = Rig::new();
        r.pointer(0, &[down(BTN_MIDDLE)]);
        assert_eq!(r.pointer(0, &[rel(REL_X, 1)]), [moved(1, 0, Some(2))]);
        r.pointer(0, &[down(BTN_RIGHT)]);
        assert_eq!(r.pointer(0, &[rel(REL_X, 1)]), [moved(1, 0, Some(1))]);
        r.pointer(0, &[down(BTN_LEFT)]);
        assert_eq!(r.pointer(0, &[rel(REL_X, 1)]), [moved(1, 0, Some(0))]);
    }

    #[test]
    fn wheels_scroll_lines_and_hi_res_axes_are_ignored() {
        let mut r = Rig::new();
        assert_eq!(
            r.pointer(
                0,
                &[
                    rel(REL_WHEEL, 1),
                    rel(REL_WHEEL_HI_RES, 120),
                    rel(REL_HWHEEL, -1),
                    rel(REL_HWHEEL_HI_RES, -120),
                    rel(REL_X, 1),
                ]
            ),
            [
                moved(1, 0, None),
                Action::Scroll {
                    vertical: 5,
                    horizontal: -5,
                    flags: Modifiers::NONE
                }
            ]
        );
        assert!(r.pointer(0, &[rel(REL_WHEEL_HI_RES, 120)]).is_empty());
    }

    #[test]
    fn modifiers_apply_across_classes() {
        let mut r = Rig::new();
        r.keys(&[down(KEY_LEFTALT)]);
        assert_eq!(
            r.pointer(0, &[down(BTN_LEFT)]),
            [Action::Button {
                button: MouseButton::LEFT,
                down: true,
                clicks: 1,
                flags: Modifiers::COMMAND
            }]
        );
    }

    #[test]
    fn absolute_frames_are_discarded() {
        let mut r = Rig::new();
        let abs = DeviceClass::Absolute(0);
        assert!(
            r.play_at(0, abs, &[down(BTN_LEFT), rel(REL_X, 3), down(KEY_A)])
                .is_empty()
        );
        let mut out = Vec::new();
        r.t.release_all(r.start, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn releasing_a_class_releases_only_what_it_holds() {
        let mut r = Rig::new();
        r.keys(&[down(KEY_LEFTSHIFT), down(KEY_A)]);
        r.pointer(0, &[down(BTN_LEFT)]);
        let mut out = Vec::new();
        r.t.release(Keyboard, r.start, &mut out);
        assert_eq!(
            out,
            [
                key(KVK_A, false, Modifiers::SHIFT),
                Action::Modifier {
                    key: KVK_SHIFT,
                    flags: Modifiers::NONE
                },
            ]
        );
        // Its keys are forgotten, so their releases don't play again.
        assert!(r.keys(&[up(KEY_A)]).is_empty());

        out.clear();
        r.t.release_all(r.start, &mut out);
        assert_eq!(out, [button(0, false, 1)]);
        out.clear();
        r.t.release_all(r.start, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn the_keymap_is_one_to_one() {
        let mut seen = BTreeSet::new();
        for code in 0..=u16::from(u8::MAX) {
            let vk = kvk(code).or(modifier(code).map(|(vk, _)| vk));
            if let Some(vk) = vk {
                assert!(seen.insert(vk), "kVK {vk} mapped twice");
                assert!(
                    kvk(code).is_none() || modifier(code).is_none(),
                    "{code} both"
                );
            }
        }
        assert!(seen.len() > 100);
    }

    fn rect(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Rect {
        Rect {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    #[test]
    fn bounding_box_of_displays() {
        // A 2560x1440 main display with a 1512x982 one to its left, as in
        // the spike.
        assert_eq!(
            Rect::bounding([(0.0, 0.0, 2560.0, 1440.0), (-1512.0, 0.0, 1512.0, 982.0)]),
            Some(rect(-1512.0, 0.0, 2559.0, 1439.0))
        );
        assert_eq!(Rect::bounding([]), None);
    }

    #[test]
    fn clamping_rereads_the_displays_only_outside_them_and_not_too_often() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let small = rect(0.0, 0.0, 99.0, 99.0);
        let big = rect(0.0, 0.0, 199.0, 99.0);
        let mut b = DisplayBounds::new(small, start);

        // Inside: never read.
        assert_eq!(
            b.clamp(50.0, 50.0, at(1000), || unreachable!()),
            (50.0, 50.0)
        );
        // Outside, but read too recently: clamped to what's known.
        let mut b = DisplayBounds::new(small, start);
        assert_eq!(b.clamp(150.0, 50.0, at(100), || big), (99.0, 50.0));
        // Later: re-read, and the new display takes it.
        assert_eq!(b.clamp(150.0, 50.0, at(600), || big), (150.0, 50.0));
        assert_eq!(b.rect(), big);
        // Pushing past the new edge re-reads at most every interval.
        let mut reads = 0;
        for ms in (600..=1600).step_by(10) {
            b.clamp(500.0, 50.0, at(ms), || {
                reads += 1;
                big
            });
        }
        assert_eq!(reads, 2);
    }
}
