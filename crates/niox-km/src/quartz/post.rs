//! Posting [`Action`]s as `CGEvent`s.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventSource,
    CGEventSourceStateID, CGEventTapLocation, CGEventType, CGGetActiveDisplayList, CGMainDisplayID,
    CGMouseButton, CGPreflightPostEventAccess, CGRequestPostEventAccess, CGScrollEventUnit,
};

use super::{Action, DisplayBounds, Modifiers, MouseButton, Rect, Translator};
use crate::caps::Capabilities;
use crate::class::DeviceClass;
use crate::event::InputEvent;
use crate::playback::Playback;

/// Creating a device failed.
#[derive(Debug, thiserror::Error)]
pub enum QuartzError {
    #[error(
        "posting input events isn't permitted; allow this binary in System Settings > Privacy & Security > Accessibility"
    )]
    NotPermitted,
    #[error("creating a Quartz event source failed")]
    Source,
}

/// A [`Playback`] that posts Quartz events for one host, through one
/// persistent `HIDSystemState` event source at the HID event tap. Its
/// "devices" are only which classes the host has sent: they share the
/// modifier state, so Command-click works across the keyboard and the
/// pointer.
///
/// Creating a device fails while posting isn't permitted, which leaves
/// the class unacknowledged until the host's next resend.
#[derive(Debug)]
pub struct QuartzPlayback {
    translator: Translator,
    poster: Option<Poster>,
    classes: BTreeSet<DeviceClass>,
    actions: Vec<Action>,
}

impl Default for QuartzPlayback {
    fn default() -> Self {
        Self::new()
    }
}

impl QuartzPlayback {
    pub fn new() -> Self {
        Self {
            translator: Translator::new(double_click_interval()),
            poster: None,
            classes: BTreeSet::new(),
            actions: Vec::new(),
        }
    }

    /// Whether this process may post input events (its Accessibility
    /// grant).
    pub fn permitted() -> bool {
        CGPreflightPostEventAccess()
    }

    /// Asks for the Accessibility grant if this process hasn't got it:
    /// the first time, macOS adds the app to the Accessibility list
    /// (switched off) and shows an alert leading there. Returns whether
    /// posting is permitted now.
    pub fn request() -> bool {
        CGRequestPostEventAccess()
    }

    /// Releases every key and button the HID system state has down, for
    /// input a previous run left held when it crashed or was killed.
    /// Returns how many it released. A key held on a real keyboard right
    /// now is released too, so call it only at startup.
    pub fn release_stuck() -> Result<usize, QuartzError> {
        if !Self::permitted() {
            return Err(QuartzError::NotPermitted);
        }
        let mut poster = Poster::new()?;
        let state = CGEventSourceStateID::HIDSystemState;
        let flags = Modifiers::NONE;
        let mut stuck = Vec::new();
        // Every kVK is below 0x7F. Caps Lock (57) and Fn (63) are never
        // posted, and modifiers are released after the keys.
        for key in (0..0x7F).filter(|k| !(54..=63).contains(k)) {
            if CGEventSource::key_state(state, key) {
                stuck.push(Action::Key {
                    key,
                    down: false,
                    flags,
                });
            }
        }
        for key in [54, 55, 56, 58, 59, 60, 61, 62] {
            if CGEventSource::key_state(state, key) {
                stuck.push(Action::Modifier { key, flags });
            }
        }
        // The buttons played: `BTN_LEFT` through `BTN_TASK`.
        for button in 0..8 {
            if CGEventSource::button_state(state, CGMouseButton(button.into())) {
                stuck.push(Action::Button {
                    button: MouseButton(button),
                    down: false,
                    clicks: 1,
                    flags,
                });
            }
        }
        let now = Instant::now();
        for &action in &stuck {
            poster.post(action, now);
        }
        Ok(stuck.len())
    }

    fn post_actions(&mut self, now: Instant) {
        if let Some(poster) = &mut self.poster {
            for &action in &self.actions {
                poster.post(action, now);
            }
        }
        self.actions.clear();
    }
}

impl Playback for QuartzPlayback {
    type Error = QuartzError;

    fn create(&mut self, class: DeviceClass, _caps: &Capabilities) -> Result<(), QuartzError> {
        self.remove(class);
        if !Self::permitted() {
            return Err(QuartzError::NotPermitted);
        }
        if self.poster.is_none() {
            self.poster = Some(Poster::new()?);
        }
        // The setting may have changed since.
        self.translator.set_double_click(double_click_interval());
        self.classes.insert(class);
        Ok(())
    }

    fn remove(&mut self, class: DeviceClass) {
        if self.classes.remove(&class) {
            let now = Instant::now();
            self.translator.release(class, now, &mut self.actions);
            self.post_actions(now);
        }
    }

    fn play(&mut self, class: DeviceClass, frame: &[InputEvent]) -> Result<(), QuartzError> {
        if self.classes.contains(&class) {
            let now = Instant::now();
            self.translator.play(class, frame, now, &mut self.actions);
            self.post_actions(now);
        }
        Ok(())
    }
}

impl Drop for QuartzPlayback {
    fn drop(&mut self) {
        let now = Instant::now();
        self.translator.release_all(now, &mut self.actions);
        self.post_actions(now);
    }
}

/// `NSEvent.doubleClickInterval`.
fn double_click_interval() -> Duration {
    Duration::try_from_secs_f64(objc2_app_kit::NSEvent::doubleClickInterval())
        .unwrap_or(Duration::from_millis(500))
}

// The client loop keeps each host's playback behind a lock that several
// threads take, which needs it to be `Send`.
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<QuartzPlayback>();
};

/// The event source every event is created from.
///
/// `objc2` doesn't mark `CGEventSource` `Send`, since Apple documents no
/// thread-safety for it. It's moved between threads but never shared:
/// only whoever has the playback mutably (the thread holding its lock)
/// uses it, so it isn't `Sync`.
#[derive(Debug)]
struct Source(CFRetained<CGEventSource>);

// SAFETY: a CFType's retain and release are thread-safe, and Quartz Event
// Services set no main-thread or run-loop requirement on a source, unlike
// AppKit objects. Posting runs on whichever thread holds the lock, one at
// a time.
#[allow(unsafe_code)]
unsafe impl Send for Source {}

#[derive(Debug)]
struct Poster {
    source: Source,
    bounds: DisplayBounds,
}

impl Poster {
    fn new() -> Result<Self, QuartzError> {
        let source =
            CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok_or(QuartzError::Source)?;
        Ok(Self {
            source: Source(source),
            bounds: DisplayBounds::new(display_rect(), Instant::now()),
        })
    }

    fn post(&mut self, action: Action, now: Instant) {
        let src = Some(&*self.source.0);
        let (event, flags) = match action {
            Action::Modifier { key, flags } => {
                let e = CGEvent::new_keyboard_event(src, key, false);
                CGEvent::set_type(e.as_deref(), CGEventType::FlagsChanged);
                (e, flags)
            }
            Action::Key { key, down, flags } => {
                (CGEvent::new_keyboard_event(src, key, down), flags)
            }
            Action::Button {
                button,
                down,
                clicks,
                flags,
            } => {
                let ty = match (button, down) {
                    (MouseButton::LEFT, true) => CGEventType::LeftMouseDown,
                    (MouseButton::LEFT, false) => CGEventType::LeftMouseUp,
                    (MouseButton::RIGHT, true) => CGEventType::RightMouseDown,
                    (MouseButton::RIGHT, false) => CGEventType::RightMouseUp,
                    (_, true) => CGEventType::OtherMouseDown,
                    (_, false) => CGEventType::OtherMouseUp,
                };
                let at = self.location();
                let e = CGEvent::new_mouse_event(src, ty, at, CGMouseButton(button.0.into()));
                CGEvent::set_integer_value_field(
                    e.as_deref(),
                    CGEventField::MouseEventClickState,
                    clicks,
                );
                (e, flags)
            }
            Action::Move {
                dx,
                dy,
                drag,
                flags,
            } => {
                let p = self.location();
                let (x, y) =
                    self.bounds
                        .clamp(p.x + f64::from(dx), p.y + f64::from(dy), now, display_rect);
                let ty = match drag {
                    None => CGEventType::MouseMoved,
                    Some(MouseButton::LEFT) => CGEventType::LeftMouseDragged,
                    Some(MouseButton::RIGHT) => CGEventType::RightMouseDragged,
                    Some(_) => CGEventType::OtherMouseDragged,
                };
                let button = CGMouseButton(drag.map_or(0, |b| b.0.into()));
                (
                    CGEvent::new_mouse_event(src, ty, CGPoint::new(x, y), button),
                    flags,
                )
            }
            Action::Scroll {
                vertical,
                horizontal,
                flags,
            } => (
                CGEvent::new_scroll_wheel_event2(
                    src,
                    CGScrollEventUnit::Line,
                    2,
                    vertical,
                    horizontal,
                    0,
                ),
                flags,
            ),
        };
        CGEvent::set_flags(event.as_deref(), CGEventFlags(flags.bits()));
        CGEvent::post(CGEventTapLocation::HIDEventTap, event.as_deref());
    }

    /// Where the pointer is now.
    fn location(&self) -> CGPoint {
        CGEvent::location(CGEvent::new(Some(&self.source.0)).as_deref())
    }
}

/// The active displays' bounding box, or the main display's alone if they
/// can't be listed.
#[allow(unsafe_code)] // CGGetActiveDisplayList writes through raw pointers.
fn display_rect() -> Rect {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut count = 0u32;
    // SAFETY: both pointers are valid for the sizes given.
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    let ids: &[CGDirectDisplayID] = if err.0 != 0 || count == 0 {
        &[CGMainDisplayID()]
    } else {
        &ids[..(count as usize).min(ids.len())]
    };
    let displays = ids.iter().map(|&id| {
        let b = CGDisplayBounds(id);
        (b.origin.x, b.origin.y, b.size.width, b.size.height)
    });
    Rect::bounding(displays).unwrap_or(Rect {
        min_x: 0.0,
        min_y: 0.0,
        max_x: 0.0,
        max_y: 0.0,
    })
}
