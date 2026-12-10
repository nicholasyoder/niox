//! What a client plays the host's frames into, so one client loop drives
//! uinput on Linux and Quartz on macOS alike.

use crate::caps::Capabilities;
use crate::class::DeviceClass;
use crate::event::InputEvent;

/// One host's virtual devices on a client, one per [`DeviceClass`].
///
/// Dropping it releases anything still held on any of its devices.
pub trait Playback {
    type Error: std::error::Error + Send + Sync + 'static;

    /// (Re)creates `class`'s device, able to emit everything in `caps`.
    /// The old device, if any, goes away first, releasing anything held
    /// on it, so on an error `class` has no device.
    fn create(&mut self, class: DeviceClass, caps: &Capabilities) -> Result<(), Self::Error>;

    /// Removes `class`'s device, if any, releasing anything held on it.
    fn remove(&mut self, class: DeviceClass);

    /// Plays one frame into `class`'s device. Frame boundaries in `frame`
    /// are skipped. A class with no device plays nothing.
    fn play(&mut self, class: DeviceClass, frame: &[InputEvent]) -> Result<(), Self::Error>;
}
