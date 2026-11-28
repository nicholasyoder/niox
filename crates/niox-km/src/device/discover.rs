//! Finding the local keyboards and mice.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use evdev::raw_stream::RawDevice;
use evdev::{EventType, KeyCode};
use tracing::{debug, warn};

use super::{DeviceError, VIRTUAL_DEVICE_PREFIX};
use crate::caps::{AbsInfo, Capabilities};
use crate::class::{DeviceClass, add_device};
use crate::event::{EV_KEY, EV_MSC, EV_REL, EV_SW};

/// `KEY_ESC`..`BTN_MISC` and `KEY_OK`..`BTN_TRIGGER_HAPPY`: keys, as
/// opposed to buttons.
const KEYS: [std::ops::Range<u16>; 2] = [0x01..0x100, 0x160..0x2c0];

/// Which physical device an input node is part of: its `phys` without
/// the trailing `/inputN` that tells a device's interfaces (or HID
/// report sets) apart, and its `uniq`, which tells Bluetooth devices
/// apart (their `phys` is the adapter's). A USB keyboard's
/// `usb-0000:00:14.0-2/input0` and its "Consumer Control" node's
/// `…-2/input1` are the same physical device.
///
/// The sysfs parent isn't used: the two nodes usually hang off
/// different USB interfaces, and every uinput device shares one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalDevice {
    phys: String,
    uniq: String,
}

impl PhysicalDevice {
    /// `None` for an empty `phys` (uinput devices, mostly): those can't
    /// be matched to anything.
    fn new(phys: &str, uniq: &str) -> Option<Self> {
        let phys = match phys.rsplit_once('/') {
            Some((device, last)) if last.starts_with("input") => device,
            _ => phys,
        };
        (!phys.is_empty()).then(|| Self {
            phys: phys.to_owned(),
            uniq: uniq.to_owned(),
        })
    }
}

/// An opened (not yet grabbed) input device.
#[derive(Debug)]
pub struct InputDevice {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) raw: RawDevice,
}

impl InputDevice {
    /// Opens one device node, whatever it is.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let raw = RawDevice::open(&path)?;
        let name = raw.name().unwrap_or_default().to_owned();
        Ok(Self { path, name, raw })
    }

    /// The device node, e.g. `/dev/input/event3`.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The name the device reports.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether this looks like a keyboard or mouse, by NKMS's heuristic:
    /// it can press the left mouse button, or both `A` and `Z`. niox's own
    /// virtual devices never count.
    pub fn is_keyboard_or_mouse(&self) -> bool {
        if self.name.starts_with(VIRTUAL_DEVICE_PREFIX) {
            return false;
        }
        self.raw.supported_keys().is_some_and(|keys| {
            keys.contains(KeyCode::BTN_LEFT)
                || (keys.contains(KeyCode::KEY_A) && keys.contains(KeyCode::KEY_Z))
        })
    }

    /// The physical device this node is part of, if its `phys` says.
    pub fn physical_device(&self) -> Option<PhysicalDevice> {
        PhysicalDevice::new(
            self.raw.physical_path().unwrap_or_default(),
            self.raw.unique_name().unwrap_or_default(),
        )
    }

    /// Whether this is another node of `of` (a captured keyboard or
    /// mouse) with keys of its own, such as the "Consumer Control" and
    /// "System Control" nodes that carry a USB keyboard's media and power
    /// keys. Those don't pass [`is_keyboard_or_mouse`](Self::is_keyboard_or_mouse)
    /// but belong with it. A standalone node with such keys (the power
    /// button, a lid switch) never shares a captured device's `phys`.
    pub fn is_companion_of(&self, of: &PhysicalDevice) -> bool {
        !self.name.starts_with(VIRTUAL_DEVICE_PREFIX)
            && !self.is_keyboard_or_mouse()
            && self.physical_device().as_ref() == Some(of)
            && self
                .raw
                .supported_keys()
                .is_some_and(|keys| keys.iter().any(|k| KEYS.iter().any(|r| r.contains(&k.0))))
    }

    /// What this device can produce, limited to what a uinput device can
    /// replay: keys, relative and absolute axes, `EV_MSC`, switches, and
    /// input properties. LEDs, sounds, force feedback, and `EV_REP` are
    /// left out: they flow toward a device, not from it, and a virtual
    /// device with `EV_REP` would autorepeat on top of the repeats it is
    /// sent.
    pub fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::new();
        let raw = &self.raw;
        // Codes come from kernel bitmaps, so they're always in range; an
        // out-of-range one would just be skipped.
        let mut add = |kind: u16, codes: &mut dyn Iterator<Item = u16>| {
            for code in codes {
                let _ = caps.insert(kind, code);
            }
        };
        if let Some(keys) = raw.supported_keys() {
            add(EV_KEY, &mut keys.iter().map(|k| k.0));
        }
        if let Some(rel) = raw.supported_relative_axes() {
            add(EV_REL, &mut rel.iter().map(|r| r.0));
        }
        if let Some(msc) = raw.misc_properties() {
            add(EV_MSC, &mut msc.iter().map(|m| m.0));
        }
        if let Some(sw) = raw.supported_switches() {
            add(EV_SW, &mut sw.iter().map(|s| s.0));
        }
        if raw.supported_events().contains(EventType::ABSOLUTE) {
            match raw.get_absinfo() {
                Ok(axes) => {
                    for (axis, info) in axes {
                        let _ = caps.insert_abs(
                            axis.0,
                            AbsInfo {
                                minimum: info.minimum(),
                                maximum: info.maximum(),
                                fuzz: info.fuzz(),
                                flat: info.flat(),
                                resolution: info.resolution(),
                            },
                        );
                    }
                }
                Err(e) => warn!(path = %self.path.display(), "reading axis ranges: {e}"),
            }
        }
        for prop in raw.properties().iter() {
            let _ = caps.insert_property(prop.0);
        }
        caps
    }
}

/// Opens every keyboard and mouse under `/dev/input`, and their
/// companion nodes (see [`InputDevice::is_companion_of`]), ordered by
/// path.
///
/// Devices that can't be opened are skipped with a warning (it is normally
/// a permissions problem, and the log says so); only failing to list the
/// directory is an error.
pub fn discover() -> Result<Vec<InputDevice>, DeviceError> {
    let all = open_all(Path::new("/dev/input"))?;
    let physical: Vec<PhysicalDevice> = all
        .iter()
        .filter(|d| d.is_keyboard_or_mouse())
        .filter_map(InputDevice::physical_device)
        .collect();
    Ok(all
        .into_iter()
        .filter(|dev| {
            let keep =
                dev.is_keyboard_or_mouse() || physical.iter().any(|p| dev.is_companion_of(p));
            if !keep {
                debug!(path = %dev.path.display(), name = dev.name, "not a keyboard or mouse");
            }
            keep
        })
        .collect())
}

/// Opens the companion nodes of `of` under `/dev/input` (see
/// [`InputDevice::is_companion_of`]), ordered by path, for when a
/// keyboard is plugged in after them.
pub fn discover_companions(of: &PhysicalDevice) -> Result<Vec<InputDevice>, DeviceError> {
    Ok(open_all(Path::new("/dev/input"))?
        .into_iter()
        .filter(|dev| dev.is_companion_of(of))
        .collect())
}

/// Opens every event node in `dir`, ordered by path.
fn open_all(dir: &Path) -> Result<Vec<InputDevice>, DeviceError> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(DeviceError::List)?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().as_bytes().starts_with(b"event"))
        .map(|e| e.path())
        .collect();
    paths.sort_by_key(|p| event_number(p));

    let mut devices = Vec::new();
    for path in paths {
        match InputDevice::open(&path) {
            Ok(dev) => devices.push(dev),
            Err(e) => warn!(path = %path.display(), "can't open input device: {e}"),
        }
    }
    Ok(devices)
}

/// `event12` sorts after `event2`.
fn event_number(path: &Path) -> (u64, PathBuf) {
    let n = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("event"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX);
    (n, path.to_path_buf())
}

/// Everything `devices` can produce, unioned per [`DeviceClass`] (see
/// [`add_device`]). An absolute device past the last absolute class is
/// left out, with a warning.
pub fn classify<'a>(
    devices: impl IntoIterator<Item = &'a InputDevice>,
) -> BTreeMap<DeviceClass, Capabilities> {
    let mut classes = BTreeMap::new();
    for dev in devices {
        if add_device(&mut classes, &dev.capabilities()).is_none() {
            warn!(path = %dev.path.display(), name = dev.name, "too many absolute devices; ignoring this one");
        }
    }
    classes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_nodes_sort_numerically() {
        let mut paths: Vec<PathBuf> = ["event10", "event2", "event1", "eventx"]
            .iter()
            .map(|n| Path::new("/dev/input").join(n))
            .collect();
        paths.sort_by_key(|p| event_number(p));
        let names: Vec<_> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["event1", "event2", "event10", "eventx"]);
    }

    #[test]
    fn physical_devices() {
        let p = |phys, uniq| PhysicalDevice::new(phys, uniq);
        // A USB keyboard's interfaces, and a unifying receiver's devices.
        assert_eq!(
            p("usb-0000:02:00.0-5.4/input0", ""),
            p("usb-0000:02:00.0-5.4/input1", "")
        );
        assert_eq!(
            p("usb-0000:02:00.0-5.3/input2:1", ""),
            p("usb-0000:02:00.0-5.3/input2:2", "")
        );
        // Another port, or a webcam's button on the same hub.
        assert_ne!(
            p("usb-0000:02:00.0-5.4/input0", ""),
            p("usb-0000:02:00.0-5/input0", "")
        );
        assert_ne!(
            p("usb-0000:02:00.0-5.4/input0", ""),
            p("usb-0000:02:00.0-5.1/button", "")
        );
        // Two Bluetooth devices on one adapter.
        assert_ne!(
            p("aa:bb:cc:dd:ee:ff", "11:22:33:44:55:66"),
            p("aa:bb:cc:dd:ee:ff", "11:22:33:44:55:77")
        );
        // The PS/2 keyboard and the ACPI power button.
        assert_ne!(p("isa0060/serio0", ""), p("PNP0C0C/button/input0", ""));
        assert_eq!(p("", ""), None);
        assert_eq!(p("/input0", ""), None);
    }

    #[test]
    fn missing_directory_is_an_error() {
        assert!(matches!(
            open_all(Path::new("/nonexistent/niox")),
            Err(DeviceError::List(_))
        ));
    }
}
