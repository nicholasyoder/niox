//! An absolute device's current axis values, so a target that gains
//! focus can be brought up to date.
//!
//! The kernel drops an `EV_ABS` event whose value hasn't changed, per
//! axis and, for multitouch, per slot. That's relative to the host's own
//! device, so a target that didn't see the earlier events (it didn't have
//! focus, or its device is new) keeps whatever it had: a touch that
//! always lands at the same Y is reported once, and a client whose device
//! still says Y=0 puts every later touch at the edge.

use std::collections::BTreeMap;

use crate::caps::Capabilities;
use crate::event::{EV_ABS, InputEvent};

/// `ABS_MT_SLOT`: which multitouch slot the `ABS_MT_*` events after it
/// are for.
pub const ABS_MT_SLOT: u16 = 0x2f;
/// `ABS_MT_TRACKING_ID`: the touch in a slot, or -1 for none.
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
/// `ABS_MT_TOUCH_MAJOR`..=`ABS_MT_TOOL_Y`: the per-slot axes.
pub(crate) const MT_AXES: std::ops::RangeInclusive<u16> = 0x30..=0x3d;
/// The most slots tracked (the kernel has no fixed limit, but devices
/// have at most a few dozen).
pub(crate) const MAX_SLOTS: usize = 64;

/// One absolute device class's axis values, as the host's kernel last
/// reported them, kept from the frames captured. Multitouch axes are kept
/// per slot when the device has slots (protocol B); without them
/// (protocol A) they aren't filtered by the kernel and aren't kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AbsoluteState {
    /// Every axis but `ABS_MT_SLOT` and the per-slot ones.
    axes: BTreeMap<u16, i32>,
    /// The current slot.
    slot: usize,
    /// Each slot's per-slot axes. Empty without `ABS_MT_SLOT`.
    slots: Vec<BTreeMap<u16, i32>>,
}

impl AbsoluteState {
    /// The state of a new device with `caps`: every axis 0 and every
    /// slot empty, as a new uinput device starts.
    pub fn new(caps: &Capabilities) -> Self {
        let mut s = Self::default();
        s.reshape(caps);
        s
    }

    /// Follows a change of capabilities, keeping the values of the axes
    /// and slots still there.
    pub fn reshape(&mut self, caps: &Capabilities) {
        let slots = caps
            .abs()
            .find(|&(code, _)| code == ABS_MT_SLOT)
            .map_or(0, |(_, info)| {
                usize::try_from(info.maximum.saturating_add(1))
                    .unwrap_or(0)
                    .min(MAX_SLOTS)
            });
        let mut axes = BTreeMap::new();
        let mut slot_axes = BTreeMap::new();
        for (code, _) in caps.abs() {
            if code == ABS_MT_SLOT {
                continue;
            }
            if MT_AXES.contains(&code) {
                if slots > 0 {
                    let empty = if code == ABS_MT_TRACKING_ID { -1 } else { 0 };
                    slot_axes.insert(code, empty);
                }
            } else {
                axes.insert(code, self.axes.get(&code).copied().unwrap_or(0));
            }
        }
        let old = std::mem::take(&mut self.slots);
        self.slots = (0..slots)
            .map(|i| {
                let mut s = slot_axes.clone();
                if let Some(had) = old.get(i) {
                    for (code, v) in s.iter_mut() {
                        if let Some(&was) = had.get(code) {
                            *v = was;
                        }
                    }
                }
                s
            })
            .collect();
        self.axes = axes;
        if self.slot >= slots {
            self.slot = 0;
        }
    }

    /// Records one event. Anything but a known axis is ignored.
    pub fn apply(&mut self, ev: &InputEvent) {
        if ev.kind != EV_ABS {
            return;
        }
        if ev.code == ABS_MT_SLOT {
            if let Ok(slot) = usize::try_from(ev.value)
                && slot < self.slots.len()
            {
                self.slot = slot;
            }
        } else if MT_AXES.contains(&ev.code) {
            if let Some(v) = self
                .slots
                .get_mut(self.slot)
                .and_then(|s| s.get_mut(&ev.code))
            {
                *v = ev.value;
            }
        } else if let Some(v) = self.axes.get_mut(&ev.code) {
            *v = ev.value;
        }
    }

    /// The events that bring a device up to date with this state: every
    /// axis, then every slot's axes, ending on the current slot. Slots
    /// are left empty (`ABS_MT_TRACKING_ID` -1) even if a touch is down,
    /// as a key held when focus moves isn't pressed on the new target: a
    /// touch in progress stays where it began, and the next one starts
    /// with the right values.
    pub fn sync(&self) -> Vec<InputEvent> {
        let abs = |code, value| InputEvent::new(EV_ABS, code, value);
        let mut events: Vec<InputEvent> = self.axes.iter().map(|(&c, &v)| abs(c, v)).collect();
        for (i, slot) in self.slots.iter().enumerate() {
            events.push(abs(ABS_MT_SLOT, slot_value(i)));
            events.extend(
                slot.iter()
                    .map(|(&code, &v)| abs(code, if code == ABS_MT_TRACKING_ID { -1 } else { v })),
            );
        }
        if !self.slots.is_empty() {
            events.push(abs(ABS_MT_SLOT, slot_value(self.slot)));
        }
        events
    }

    /// Ends every touch in progress (for a target losing focus), ending
    /// on the current slot. Empty if there's none.
    pub fn end_touches(&self) -> Vec<InputEvent> {
        let abs = |code, value| InputEvent::new(EV_ABS, code, value);
        let mut events = Vec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.get(&ABS_MT_TRACKING_ID).is_some_and(|&id| id != -1) {
                events.push(abs(ABS_MT_SLOT, slot_value(i)));
                events.push(abs(ABS_MT_TRACKING_ID, -1));
            }
        }
        if !events.is_empty() {
            events.push(abs(ABS_MT_SLOT, slot_value(self.slot)));
        }
        events
    }
}

pub(crate) fn slot_value(slot: usize) -> i32 {
    // Below MAX_SLOTS.
    i32::try_from(slot).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::AbsInfo;

    const ABS_X: u16 = 0x00;
    const ABS_Y: u16 = 0x01;
    const MT_X: u16 = 0x35;
    const MT_Y: u16 = 0x36;

    fn abs(code: u16, value: i32) -> InputEvent {
        InputEvent::new(EV_ABS, code, value)
    }

    fn range(maximum: i32) -> AbsInfo {
        AbsInfo {
            maximum,
            ..AbsInfo::default()
        }
    }

    /// A two-slot touchpad.
    fn touchpad() -> Capabilities {
        let mut c = Capabilities::new();
        for code in [ABS_X, ABS_Y, MT_X, MT_Y] {
            c.insert_abs(code, range(1000)).unwrap();
        }
        c.insert_abs(ABS_MT_SLOT, range(1)).unwrap();
        c.insert_abs(ABS_MT_TRACKING_ID, range(65535)).unwrap();
        c
    }

    #[test]
    fn starts_like_a_new_device() {
        let s = AbsoluteState::new(&touchpad());
        assert_eq!(
            s.sync(),
            [
                abs(ABS_X, 0),
                abs(ABS_Y, 0),
                abs(ABS_MT_SLOT, 0),
                abs(MT_X, 0),
                abs(MT_Y, 0),
                abs(ABS_MT_TRACKING_ID, -1),
                abs(ABS_MT_SLOT, 1),
                abs(MT_X, 0),
                abs(MT_Y, 0),
                abs(ABS_MT_TRACKING_ID, -1),
                abs(ABS_MT_SLOT, 0),
            ]
        );
        assert!(s.end_touches().is_empty());
    }

    #[test]
    fn tracks_axes_per_slot() {
        let mut s = AbsoluteState::new(&touchpad());
        for ev in [
            abs(ABS_MT_TRACKING_ID, 7),
            abs(MT_X, 100),
            abs(MT_Y, 200),
            abs(ABS_X, 100),
            abs(ABS_Y, 200),
            abs(ABS_MT_SLOT, 1),
            abs(ABS_MT_TRACKING_ID, 8),
            abs(MT_X, 300),
            // Out of range: ignored.
            abs(ABS_MT_SLOT, 5),
            abs(MT_Y, 400),
        ] {
            s.apply(&ev);
        }
        assert_eq!(
            s.sync(),
            [
                abs(ABS_X, 100),
                abs(ABS_Y, 200),
                abs(ABS_MT_SLOT, 0),
                abs(MT_X, 100),
                abs(MT_Y, 200),
                abs(ABS_MT_TRACKING_ID, -1),
                abs(ABS_MT_SLOT, 1),
                abs(MT_X, 300),
                abs(MT_Y, 400),
                abs(ABS_MT_TRACKING_ID, -1),
                abs(ABS_MT_SLOT, 1),
            ],
            "touches in progress aren't carried over"
        );
        assert_eq!(
            s.end_touches(),
            [
                abs(ABS_MT_SLOT, 0),
                abs(ABS_MT_TRACKING_ID, -1),
                abs(ABS_MT_SLOT, 1),
                abs(ABS_MT_TRACKING_ID, -1),
                abs(ABS_MT_SLOT, 1),
            ]
        );
    }

    #[test]
    fn without_slots_multitouch_axes_are_not_kept() {
        let mut c = Capabilities::new();
        c.insert_abs(ABS_X, range(10)).unwrap();
        c.insert_abs(MT_X, range(10)).unwrap();
        let mut s = AbsoluteState::new(&c);
        s.apply(&abs(MT_X, 3));
        s.apply(&abs(ABS_X, 4));
        assert_eq!(s.sync(), [abs(ABS_X, 4)]);
    }

    #[test]
    fn reshape_keeps_values() {
        let mut c = Capabilities::new();
        c.insert_abs(ABS_X, range(10)).unwrap();
        let mut s = AbsoluteState::new(&c);
        s.apply(&abs(ABS_X, 4));
        s.reshape(&touchpad());
        assert_eq!(s.sync()[..2], [abs(ABS_X, 4), abs(ABS_Y, 0)]);
        s.apply(&abs(ABS_MT_SLOT, 1));
        s.apply(&abs(MT_Y, 9));
        s.reshape(&touchpad());
        assert_eq!(s.slot, 1);
        assert_eq!(s.slots[1][&MT_Y], 9);
    }
}
