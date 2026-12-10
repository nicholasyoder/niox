//! The device half of KM: finding and grabbing the local keyboards and
//! mice, reading their frames, and playing frames into a uinput device.
//!
//! - [`discover`] lists the devices that look like keyboards or mice (as
//!   NKMS decides it), never including niox's own virtual devices, plus
//!   the other nodes of the same physical devices that have keys (a USB
//!   keyboard's media and power keys), and
//!   [`classify`] combines what they can produce, per
//!   [`DeviceClass`](crate::DeviceClass).
//! - [`Capture`] waits for keys to be released, grabs a device exclusively,
//!   and delivers its events one frame at a time. A `SYN_DROPPED` is
//!   recovered from by comparing against the kernel's key state, so a lost
//!   release can't leave a key stuck down, and by re-reading its axis
//!   values. [`Capture::absolute_state`] reads them at any time.
//! - [`VirtualDevice`] is a uinput device for one class, created from
//!   [`Capabilities`](crate::Capabilities), that plays frames.
//!   [`UinputPlayback`] is a [`Playback`](crate::Playback) of one per
//!   class.
//! - [`Monitor`] reports input device nodes as they're plugged in and
//!   unplugged, from the kernel's uevents.
//! - [`Stop`] is a shutdown signal every device loop watches. A
//!   [`StopGuard`] triggers it when dropped, including while a thread
//!   unwinds from a panic, so one thread failing never leaves the others
//!   holding grabs with nobody replaying their input.
//!
//! Cleanup doesn't depend on any of this running, though: the kernel
//! releases a grab and destroys a uinput device when their file descriptor
//! closes, which happens on drop, on unwind, and on any process exit
//! (including `SIGKILL`). The guards above make the *orderly* case prompt.

mod absolute;
mod capture;
mod discover;
mod monitor;
mod stop;
mod virt;

use std::io;
use std::path::PathBuf;

pub use capture::{Capture, CaptureEnd};
pub use discover::{InputDevice, PhysicalDevice, classify, discover, discover_companions};
pub use monitor::{Monitor, MonitorEvent};
pub use stop::{Stop, StopGuard};
pub use virt::{UinputPlayback, VirtualDevice};

/// How the name of every uinput device niox creates starts (the rest is
/// its [`DeviceClass`](crate::DeviceClass)). Discovery skips devices
/// named so, so niox never captures its own output.
pub const VIRTUAL_DEVICE_PREFIX: &str = "niox virtual ";

/// A device operation that failed. Each variant names the device involved
/// and carries the OS error as its source.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("listing input devices")]
    List(#[source] io::Error),
    #[error("grabbing {0}")]
    Grab(PathBuf, #[source] io::Error),
    #[error("reading {0}")]
    Read(PathBuf, #[source] io::Error),
    #[error("creating a uinput device")]
    Create(#[source] io::Error),
    #[error("writing to the uinput device")]
    Write(#[source] io::Error),
    #[error("waiting for input")]
    Poll(#[source] io::Error),
}
