//! Reading an absolute device's current axis values from the kernel.

#![allow(unsafe_code)] // EVIOCGMTSLOTS, which evdev doesn't wrap.

use std::os::fd::{AsFd as _, AsRawFd as _};

use tracing::warn;

use super::InputDevice;
use crate::abs::{ABS_MT_SLOT, MAX_SLOTS, MT_AXES, slot_value};
use crate::event::{EV_ABS, InputEvent};

// struct input_mt_request_layout { __u32 code; __s32 values[num_slots]; },
// as an i32 buffer: the code goes in first, the values come back after.
nix::ioctl_read_buf!(eviocgmtslots, b'E', 0x0a, i32);

/// `dev`'s current axis values, as events that set them (in the form
/// [`AbsoluteState::sync`](crate::AbsoluteState::sync) produces, but with
/// the touches in progress): every axis (`EVIOCGABS`), then, if it has
/// multitouch slots, each slot's axes (`EVIOCGMTSLOTS`), ending on the
/// current slot. Empty for a device without absolute axes. An axis that
/// can't be read is left out, with a warning.
pub(super) fn absolute_state(dev: &InputDevice) -> Vec<InputEvent> {
    let Some(axes) = dev.raw.supported_absolute_axes() else {
        return Vec::new();
    };
    let state = match dev.raw.get_abs_state() {
        Ok(s) => s,
        Err(e) => {
            warn!(path = %dev.path.display(), "reading axis values: {e}");
            return Vec::new();
        }
    };
    let abs = |code, value| InputEvent::new(EV_ABS, code, value);
    let codes: Vec<u16> = axes.iter().map(|a| a.0).collect();
    let mut events: Vec<InputEvent> = codes
        .iter()
        .filter(|&&c| c != ABS_MT_SLOT && !MT_AXES.contains(&c))
        .map(|&c| abs(c, state[usize::from(c)].value))
        .collect();
    if !codes.contains(&ABS_MT_SLOT) {
        return events;
    }
    let slot = state[usize::from(ABS_MT_SLOT)];
    let slots = usize::try_from(slot.maximum.saturating_add(1))
        .unwrap_or(0)
        .min(MAX_SLOTS);
    let mut per_axis = Vec::new();
    for &code in codes.iter().filter(|c| MT_AXES.contains(c)) {
        let mut buf = vec![0i32; 1 + slots];
        buf[0] = i32::from(code);
        let fd = dev.raw.as_fd().as_raw_fd();
        // SAFETY: the buffer is the request's size (it's passed with its
        // length) and outlives the call; the kernel reads the code from
        // its start and writes at most that many values after it.
        match unsafe { eviocgmtslots(fd, &mut buf) } {
            Ok(_) => per_axis.push((code, buf)),
            Err(e) => warn!(path = %dev.path.display(), code, "reading slot values: {e}"),
        }
    }
    if per_axis.is_empty() {
        return events;
    }
    for i in 0..slots {
        events.push(abs(ABS_MT_SLOT, slot_value(i)));
        events.extend(per_axis.iter().map(|(code, buf)| abs(*code, buf[1 + i])));
    }
    events.push(abs(ABS_MT_SLOT, slot.value));
    events
}
