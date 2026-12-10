//! uinput playback.

use std::collections::BTreeMap;

use evdev::uinput::VirtualDevice as Uinput;
use evdev::{
    AbsInfo as EvAbsInfo, AbsoluteAxisCode, AttributeSet, BusType, InputId, KeyCode, MiscCode,
    PropType, RelativeAxisCode, SwitchCode, UinputAbsSetup,
};

use super::{DeviceError, VIRTUAL_DEVICE_PREFIX};
use crate::caps::Capabilities;
use crate::class::DeviceClass;
use crate::event::{EV_KEY, EV_MSC, EV_REL, EV_SW, InputEvent};
use crate::playback::Playback;

/// A uinput device that plays frames for one [`DeviceClass`], named for
/// it (`niox virtual keyboard`, `niox virtual pointer`, `niox virtual
/// absolute 1`, ...). The kernel destroys it when this is dropped (its
/// file descriptor closes), releasing anything held on it.
#[derive(Debug)]
pub struct VirtualDevice {
    dev: Uinput,
    caps: Capabilities,
    buf: Vec<evdev::InputEvent>,
}

impl VirtualDevice {
    /// Creates `class`'s device, able to emit everything in `caps`. Event
    /// types a uinput device can't be set up for here (LEDs, sounds, force
    /// feedback, `EV_REP`) are ignored.
    pub fn create(class: DeviceClass, caps: &Capabilities) -> Result<Self, DeviceError> {
        // The product id tells the classes apart too, for udev rules and
        // libinput quirks.
        let product = 1 + u16::from(class.to_byte());
        let id = InputId::new(BusType::BUS_VIRTUAL, 0x6e78, product, 1);
        let name = format!("{VIRTUAL_DEVICE_PREFIX}{class}");
        let mut builder = Uinput::builder()
            .map_err(DeviceError::Create)?
            .name(&name)
            .input_id(id);
        for (kind, codes) in caps.types() {
            let codes = codes.iter().copied();
            builder = match kind {
                EV_KEY => builder.with_keys(&codes.map(KeyCode).collect::<AttributeSet<_>>()),
                EV_REL => builder
                    .with_relative_axes(&codes.map(RelativeAxisCode).collect::<AttributeSet<_>>()),
                EV_MSC => builder.with_msc(&codes.map(MiscCode).collect::<AttributeSet<_>>()),
                EV_SW => builder.with_switches(&codes.map(SwitchCode).collect::<AttributeSet<_>>()),
                _ => Ok(builder), // EV_ABS below; anything else unsupported
            }
            .map_err(DeviceError::Create)?;
        }
        for (code, info) in caps.abs() {
            let info = EvAbsInfo::new(
                0,
                info.minimum,
                info.maximum,
                info.fuzz,
                info.flat,
                info.resolution,
            );
            builder = builder
                .with_absolute_axis(&UinputAbsSetup::new(AbsoluteAxisCode(code), info))
                .map_err(DeviceError::Create)?;
        }
        let props: AttributeSet<PropType> = caps.properties().map(PropType).collect();
        if props.iter().next().is_some() {
            builder = builder
                .with_properties(&props)
                .map_err(DeviceError::Create)?;
        }
        let dev = builder.build().map_err(DeviceError::Create)?;
        Ok(Self {
            dev,
            caps: caps.clone(),
            buf: Vec::new(),
        })
    }

    /// What this device was created with.
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// Plays one frame, followed by a `SYN_REPORT`. Frame boundaries in
    /// `frame` are skipped. Events the device can't emit are dropped by
    /// the kernel. An empty frame plays nothing.
    pub fn play(&mut self, frame: &[InputEvent]) -> Result<(), DeviceError> {
        self.buf.clear();
        self.buf.extend(
            frame
                .iter()
                .filter(|ev| !ev.is_frame_boundary())
                .map(|ev| evdev::InputEvent::new(ev.kind, ev.code, ev.value)),
        );
        if self.buf.is_empty() {
            return Ok(());
        }
        self.dev.emit(&self.buf).map_err(DeviceError::Write)
    }
}

/// A [`Playback`] into uinput: a [`VirtualDevice`] per class. A device's
/// file descriptor closing (on removal, replacement, or drop) is what
/// releases anything held on it.
#[derive(Debug, Default)]
pub struct UinputPlayback {
    devs: BTreeMap<DeviceClass, VirtualDevice>,
}

impl UinputPlayback {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Playback for UinputPlayback {
    type Error = DeviceError;

    fn create(&mut self, class: DeviceClass, caps: &Capabilities) -> Result<(), DeviceError> {
        self.devs.remove(&class);
        self.devs.insert(class, VirtualDevice::create(class, caps)?);
        Ok(())
    }

    fn remove(&mut self, class: DeviceClass) {
        self.devs.remove(&class);
    }

    fn play(&mut self, class: DeviceClass, frame: &[InputEvent]) -> Result<(), DeviceError> {
        match self.devs.get_mut(&class) {
            Some(dev) => dev.play(frame),
            None => Ok(()),
        }
    }
}
