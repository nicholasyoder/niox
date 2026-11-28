//! Device classes: which virtual device a captured device's input plays
//! into.
//!
//! Capabilities are unioned only within a class, never across: a
//! touchpad's `ABS_MT_*` axes, `BTN_TOOL_FINGER`, and
//! `INPUT_PROP_BUTTONPAD` on the same device as a keyboard make libinput
//! treat the whole device as a touchpad (and drop its keys and relative
//! motion), and absolute ranges from different devices would widen each
//! other. So there's one device for every keyboard, one for every
//! relative pointer, and one per distinct absolute device (touchpad,
//! tablet, touchscreen, a VM's absolute mouse).

use std::collections::BTreeMap;
use std::fmt;

use crate::caps::Capabilities;
use crate::event::{EV_ABS, EV_KEY, EV_REL};

/// The most absolute-device classes a host uses, so a client never makes
/// more than this many absolute devices for one host.
pub const MAX_ABSOLUTE: u8 = 16;

/// `BTN_MOUSE`..`BTN_JOYSTICK`: mouse buttons.
const MOUSE_BUTTONS: std::ops::Range<u16> = 0x110..0x120;
/// `REL_X`, `REL_Y`: relative pointer motion.
const POINTER_MOTION: [u16; 2] = [0x00, 0x01];
/// `ABS_X`, `ABS_Y`, `ABS_MT_POSITION_X`, `ABS_MT_POSITION_Y`: absolute
/// positions.
const ABSOLUTE_POSITION: [u16; 4] = [0x00, 0x01, 0x35, 0x36];

/// Which virtual device a frame plays into. On the wire it's one byte:
/// 0 keyboard, 1 pointer, 2 + *n* absolute device *n*.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DeviceClass {
    /// Keyboards: devices with no position (relative or absolute) and no
    /// mouse buttons, including the "Consumer Control" and "System
    /// Control" nodes of a keyboard's media and power keys, whose
    /// `ABS_VOLUME` or `REL_HWHEEL` don't make them pointers.
    Keyboard,
    /// Relative pointers (mice, trackballs, trackpoints), including
    /// keyboards with a built-in relative pointer.
    Pointer,
    /// One absolute device (touchpad, tablet, touchscreen, absolute
    /// mouse), below [`MAX_ABSOLUTE`]. Devices with exactly the same
    /// capabilities (the same model, or one unplugged and plugged back
    /// in) share one.
    Absolute(u8),
}

impl DeviceClass {
    /// The class a device with `caps` belongs in, apart from which
    /// absolute device: anything with an absolute position (`ABS_X`,
    /// `ABS_Y`, or their multitouch counterparts) is absolute, then
    /// anything with relative motion (`REL_X`, `REL_Y`) or a mouse button
    /// is a pointer, and the rest are keyboards. Other axes alone, such
    /// as a media-key node's `ABS_VOLUME` or `REL_HWHEEL`, or a mouse's
    /// `ABS_VOLUME`, don't decide it.
    pub fn kind_of(caps: &Capabilities) -> DeviceKind {
        let codes = |kind: u16| caps.types().find(|&(k, _)| k == kind).map(|(_, c)| c);
        let any =
            |kind: u16, of: &[u16]| codes(kind).is_some_and(|c| of.iter().any(|x| c.contains(x)));
        if any(EV_ABS, &ABSOLUTE_POSITION) {
            DeviceKind::Absolute
        } else if any(EV_REL, &POINTER_MOTION)
            || codes(EV_KEY).is_some_and(|keys| keys.range(MOUSE_BUTTONS).next().is_some())
        {
            DeviceKind::Pointer
        } else {
            DeviceKind::Keyboard
        }
    }

    pub fn to_byte(self) -> u8 {
        match self {
            DeviceClass::Keyboard => 0,
            DeviceClass::Pointer => 1,
            DeviceClass::Absolute(n) => 2 + n,
        }
    }

    /// `None` for a byte no class has.
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(DeviceClass::Keyboard),
            1 => Some(DeviceClass::Pointer),
            b if b - 2 < MAX_ABSOLUTE => Some(DeviceClass::Absolute(b - 2)),
            _ => None,
        }
    }
}

impl fmt::Display for DeviceClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeviceClass::Keyboard => f.write_str("keyboard"),
            DeviceClass::Pointer => f.write_str("pointer"),
            DeviceClass::Absolute(n) => write!(f, "absolute {}", n + 1),
        }
    }
}

/// A [`DeviceClass`] without the absolute device's number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Keyboard,
    Pointer,
    Absolute,
}

/// The class a device with `caps` joins, given the classes so far: its
/// keyboard or pointer class, or the absolute class with exactly its
/// capabilities, or else the lowest unused absolute class. `None` if it's
/// absolute and all [`MAX_ABSOLUTE`] are taken.
pub fn class_for(
    classes: &BTreeMap<DeviceClass, Capabilities>,
    caps: &Capabilities,
) -> Option<DeviceClass> {
    match DeviceClass::kind_of(caps) {
        DeviceKind::Keyboard => Some(DeviceClass::Keyboard),
        DeviceKind::Pointer => Some(DeviceClass::Pointer),
        DeviceKind::Absolute => {
            let same = classes.iter().find_map(|(&class, have)| {
                (matches!(class, DeviceClass::Absolute(_)) && have == caps).then_some(class)
            });
            same.or_else(|| {
                (0..MAX_ABSOLUTE)
                    .map(DeviceClass::Absolute)
                    .find(|class| !classes.contains_key(class))
            })
        }
    }
}

/// Adds a device to the class it belongs in (see [`class_for`]), growing
/// that class's capabilities to cover it. Returns the class, or `None` if
/// there's no room for it.
pub fn add_device(
    classes: &mut BTreeMap<DeviceClass, Capabilities>,
    caps: &Capabilities,
) -> Option<DeviceClass> {
    let class = class_for(classes, caps)?;
    classes.entry(class).or_default().union_with(caps);
    Some(class)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::AbsInfo;

    const KEY_A: u16 = 30;
    const BTN_LEFT: u16 = 0x110;

    fn keyboard() -> Capabilities {
        let mut c = Capabilities::new();
        c.insert(EV_KEY, KEY_A).unwrap();
        c
    }

    fn mouse() -> Capabilities {
        let mut c = Capabilities::new();
        c.insert(EV_KEY, BTN_LEFT).unwrap();
        c.insert(EV_REL, 0).unwrap();
        c
    }

    fn touchpad(width: i32) -> Capabilities {
        let mut c = Capabilities::new();
        c.insert(EV_KEY, BTN_LEFT).unwrap();
        c.insert_abs(
            0x35,
            AbsInfo {
                maximum: width,
                ..AbsInfo::default()
            },
        )
        .unwrap();
        c.insert_property(2).unwrap();
        c
    }

    #[test]
    fn kinds() {
        assert_eq!(DeviceClass::kind_of(&keyboard()), DeviceKind::Keyboard);
        assert_eq!(DeviceClass::kind_of(&mouse()), DeviceKind::Pointer);
        assert_eq!(DeviceClass::kind_of(&touchpad(10)), DeviceKind::Absolute);
        // Buttons alone make a pointer; a keyboard with a pointing stick
        // is a pointer too.
        let mut buttons = Capabilities::new();
        buttons.insert(EV_KEY, BTN_LEFT).unwrap();
        assert_eq!(DeviceClass::kind_of(&buttons), DeviceKind::Pointer);
        let mut both = keyboard();
        both.union_with(&mouse());
        assert_eq!(DeviceClass::kind_of(&both), DeviceKind::Pointer);
        assert_eq!(
            DeviceClass::kind_of(&Capabilities::new()),
            DeviceKind::Keyboard
        );
    }

    #[test]
    fn other_axes_dont_decide_the_kind() {
        const KEY_VOLUMEUP: u16 = 115;
        const REL_HWHEEL: u16 = 0x06;
        const ABS_VOLUME: u16 = 0x20;
        // A keyboard's "Consumer Control" node, as many report it.
        let mut media = Capabilities::new();
        media.insert(EV_KEY, KEY_VOLUMEUP).unwrap();
        media.insert(EV_REL, REL_HWHEEL).unwrap();
        media
            .insert_abs(
                ABS_VOLUME,
                AbsInfo {
                    maximum: 1023,
                    ..AbsInfo::default()
                },
            )
            .unwrap();
        assert_eq!(DeviceClass::kind_of(&media), DeviceKind::Keyboard);
        // A mouse with ABS_VOLUME (a Logitech MX Vertical) is a pointer.
        let mut mx = mouse();
        mx.insert_abs(ABS_VOLUME, AbsInfo::default()).unwrap();
        assert_eq!(DeviceClass::kind_of(&mx), DeviceKind::Pointer);
        // ABS_MT_POSITION_X alone is absolute.
        assert_eq!(DeviceClass::kind_of(&touchpad(10)), DeviceKind::Absolute);
    }

    #[test]
    fn bytes_round_trip() {
        for b in 0..=u8::MAX {
            match DeviceClass::from_byte(b) {
                Some(class) => assert_eq!(class.to_byte(), b),
                None => assert!(b >= 2 + MAX_ABSOLUTE),
            }
        }
        assert_eq!(DeviceClass::from_byte(0), Some(DeviceClass::Keyboard));
        assert_eq!(DeviceClass::from_byte(3), Some(DeviceClass::Absolute(1)));
    }

    #[test]
    fn unions_only_within_a_class() {
        let mut classes = BTreeMap::new();
        assert_eq!(
            add_device(&mut classes, &keyboard()),
            Some(DeviceClass::Keyboard)
        );
        assert_eq!(
            add_device(&mut classes, &mouse()),
            Some(DeviceClass::Pointer)
        );
        let (a, b) = (touchpad(100), touchpad(200));
        assert_eq!(add_device(&mut classes, &a), Some(DeviceClass::Absolute(0)));
        assert_eq!(add_device(&mut classes, &b), Some(DeviceClass::Absolute(1)));
        // The same touchpad again (replugged) rejoins its class.
        assert_eq!(add_device(&mut classes, &a), Some(DeviceClass::Absolute(0)));
        assert_eq!(classes[&DeviceClass::Keyboard], keyboard());
        assert_eq!(classes[&DeviceClass::Absolute(0)], a);
        assert_eq!(classes[&DeviceClass::Absolute(1)], b);
    }

    #[test]
    fn absolute_classes_run_out() {
        let mut classes = BTreeMap::new();
        for width in 0..i32::from(MAX_ABSOLUTE) {
            assert!(add_device(&mut classes, &touchpad(width)).is_some());
        }
        assert_eq!(add_device(&mut classes, &touchpad(-1)), None);
        assert_eq!(
            add_device(&mut classes, &touchpad(0)),
            Some(DeviceClass::Absolute(0))
        );
        assert_eq!(
            add_device(&mut classes, &keyboard()),
            Some(DeviceClass::Keyboard)
        );
    }
}
