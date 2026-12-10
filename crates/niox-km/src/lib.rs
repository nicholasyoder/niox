//! niox's keyboard/mouse subsystem. See ARCHITECTURE.md.
//!
//! Most of it is I/O-free: plain state machines over [`InputEvent`]s and
//! [`Message`]s, with time passed in, so it is tested without devices or
//! sockets. [`device`] is the device half (evdev capture, uinput playback),
//! and nioxd wires the two to the transport.
//!
//! - [`wire`]: KM messages, carried as `Subsystem::Km` transport payloads.
//!   Each evdev frame (the events up to a `SYN_REPORT`) travels as one
//!   datagram, so a frame is never split or reordered internally.
//! - [`DeviceClass`]: which of a client's virtual devices (keyboard,
//!   relative pointer, or one per absolute device) a captured device's
//!   input plays into. Capabilities are unioned only within a class.
//! - [`Switcher`]: the focus-switch hotkey, ported from NKMS.
//! - [`HotkeyCapture`]: recording the next key combination pressed, to
//!   set the hotkey by pressing it.
//! - [`FocusRing`]: cycling focus over the host and its clients as they
//!   come and go.
//! - [`HeldKeys`]: which keys are down on a target, so they can be
//!   released when focus leaves it or its connection drops.
//! - [`AbsoluteState`]: an absolute device's axis values, so a target
//!   gaining focus can be brought up to date (the kernel drops values
//!   that haven't changed).
//! - [`HostKm`] and [`ClientKm`]: the two ends of the protocol, built from
//!   the above, including the acknowledged capabilities exchange.
//! - [`Hosts`]: the client loop, shared by nioxd and niox-mac: each host's
//!   [`ClientKm`] wired to the transport and a [`Playback`].
//! - [`Playback`]: what a client plays frames into, one device per class:
//!   uinput on Linux ([`device::UinputPlayback`]), Quartz events on macOS.
//! - [`quartz`]: translating frames into Quartz events, NKMS's way. Only
//!   the posting is macOS-only.
//! - [`device`] (Linux): discovering, grabbing, and reading keyboards and
//!   mice, and playing frames into a uinput device.

mod abs;
mod caps;
mod capture;
mod class;
mod client;
#[cfg(target_os = "linux")]
pub mod device;
mod event;
mod focus;
mod held;
mod host;
mod hosts;
mod hotkey;
mod playback;
pub mod quartz;
pub mod wire;

pub use abs::{ABS_MT_SLOT, ABS_MT_TRACKING_ID, AbsoluteState};
pub use caps::{AbsInfo, Capabilities, CapsError};
pub use capture::{Captured, HotkeyCapture, MAX_CAPTURED_KEYS};
pub use class::{DeviceClass, DeviceKind, MAX_ABSOLUTE, add_device, class_for};
pub use client::{ClientKm, ClientOutput};
pub use event::*;
pub use focus::{FocusRing, Target, Unavailable};
pub use held::HeldKeys;
pub use host::{
    CAPS_RESEND_INITIAL, CAPS_RESEND_MAX, CapabilitiesTooLarge, HostKm, HostOutput,
    UnexpectedMessage,
};
pub use hosts::{Hosts, send};
pub use hotkey::{Decision, Switcher};
pub use playback::Playback;
pub use wire::{MAX_FRAME_EVENTS, Message, WireError};
