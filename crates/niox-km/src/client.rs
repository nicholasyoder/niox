//! The client side of the KM protocol, free of devices and sockets.

use std::collections::BTreeMap;

use crate::caps::Capabilities;
use crate::class::DeviceClass;
use crate::event::InputEvent;
use crate::held::HeldKeys;
use crate::wire::Message;

/// What to do in response to one message from the host, in field order:
/// recreate `class`'s device, play events into it, then send the reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientOutput {
    /// The virtual device the message is about. A focus message isn't
    /// about one: it has [`DeviceClass::Keyboard`], with nothing to
    /// recreate or play.
    pub class: DeviceClass,
    /// (Re)create `class`'s virtual device with these capabilities.
    /// Destroying the old device releases anything held on it. Empty
    /// capabilities mean no device (the host has nothing in this class
    /// yet).
    pub recreate: Option<Capabilities>,
    /// Play these events into `class`'s device (then `SYN_REPORT`). Empty
    /// for nothing to play.
    pub play: Vec<InputEvent>,
    /// Send this back to the host.
    pub reply: Option<Message>,
    /// The host's focus moved to this machine (`true`) or away from it.
    pub focused: Option<bool>,
}

impl ClientOutput {
    fn new(class: DeviceClass) -> Self {
        Self {
            class,
            recreate: None,
            play: Vec::new(),
            reply: None,
            focused: None,
        }
    }
}

/// One virtual device's state.
#[derive(Debug, Default)]
struct Device {
    caps: Capabilities,
    held: HeldKeys,
}

/// One client's KM state for the host driving it: a virtual device per
/// [`DeviceClass`] the host has sent capabilities for.
///
/// Frames carry a per-session sequence number, shared by every class.
/// Frames normally arrive in order on a LAN, but if one arrives after a
/// newer one (reordered), only its key releases are played: a stale press
/// or motion is dropped, since replaying it late could leave a key stuck
/// down, while a release can only ever un-stick one. Frames for a class
/// whose device doesn't exist yet are dropped.
///
/// The host also says when its focus moves to or away from this machine
/// ([`ClientKm::is_focused`]). Focus messages are numbered too, so a late
/// resend of an older one doesn't undo a newer one.
#[derive(Debug, Default)]
pub struct ClientKm {
    devices: BTreeMap<DeviceClass, Device>,
    last_seq: Option<u32>,
    focused: bool,
    /// The newest focus message's generation in this session.
    focus_generation: Option<u32>,
}

impl ClientKm {
    pub fn new() -> Self {
        Self::default()
    }

    /// The capabilities of `class`'s current device, if it has been
    /// created.
    pub fn capabilities(&self, class: DeviceClass) -> Option<&Capabilities> {
        self.devices.get(&class).map(|d| &d.caps)
    }

    /// The host's focus is on this machine, as last told in this session.
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// Creating `class`'s device failed: forget it, so the host's next
    /// resend of its capabilities (which went unacknowledged) tries again.
    pub fn forget(&mut self, class: DeviceClass) {
        self.devices.remove(&class);
    }

    /// Handles one message from the host. Returns `None` for a message a
    /// client never expects (an acknowledgment), for the caller to log.
    pub fn on_message(&mut self, message: Message) -> Option<ClientOutput> {
        match message {
            Message::Capabilities {
                class,
                generation,
                caps,
            } => {
                let mut out = ClientOutput::new(class);
                out.reply = Some(Message::CapabilitiesAck { class, generation });
                // Recreate only if the device would gain something, and
                // never drop what it had: devices can come and go on the
                // host, and churning the client's device for that would
                // be disruptive.
                let grown = match self.devices.get(&class) {
                    Some(have) if have.caps.covers(&caps) => None,
                    Some(have) => {
                        let mut union = have.caps.clone();
                        union.union_with(&caps);
                        Some(union)
                    }
                    None => Some(caps),
                };
                if let Some(caps) = grown {
                    self.devices.insert(
                        class,
                        Device {
                            caps: caps.clone(),
                            held: HeldKeys::new(),
                        },
                    );
                    out.recreate = Some(caps);
                }
                Some(out)
            }
            Message::Frame { class, seq, events } => {
                let mut out = ClientOutput::new(class);
                let Some(dev) = self.devices.get_mut(&class) else {
                    return Some(out);
                };
                let fresh = self.last_seq.is_none_or(|last| is_newer(seq, last));
                if fresh {
                    self.last_seq = Some(seq);
                }
                out.play = events
                    .into_iter()
                    .filter(|ev| {
                        if fresh {
                            dev.held.filter(ev)
                        } else {
                            dev.held.filter_release_only(ev)
                        }
                    })
                    .collect();
                Some(out)
            }
            Message::Focus {
                generation,
                focused,
            } => {
                let mut out = ClientOutput::new(DeviceClass::Keyboard);
                out.reply = Some(Message::FocusAck { generation });
                if self
                    .focus_generation
                    .is_none_or(|last| is_newer(generation, last))
                {
                    self.focus_generation = Some(generation);
                    if self.focused != focused {
                        self.focused = focused;
                        out.focused = Some(focused);
                    }
                }
                Some(out)
            }
            Message::CapabilitiesAck { .. } | Message::FocusAck { .. } => None,
        }
    }

    /// The session with the host is gone: release everything it left held,
    /// per device. The devices stay, ready for the next session.
    /// It no longer has focus here.
    pub fn host_down(&mut self) -> Vec<(DeviceClass, Vec<InputEvent>)> {
        self.last_seq = None;
        self.focused = false;
        self.focus_generation = None;
        self.devices
            .iter_mut()
            .map(|(&class, dev)| (class, dev.held.release_all()))
            .filter(|(_, releases)| !releases.is_empty())
            .collect()
    }
}

/// Serial-number comparison (RFC 1982), so sequence numbers can wrap.
fn is_newer(seq: u32, last: u32) -> bool {
    (seq.wrapping_sub(last) as i32) > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EV_KEY, EV_REL, KEY_DOWN, KEY_UP};

    use DeviceClass::{Keyboard, Pointer};

    fn caps(codes: &[u16]) -> Capabilities {
        let mut c = Capabilities::new();
        for &code in codes {
            c.insert(EV_KEY, code).unwrap();
        }
        c
    }

    fn caps_msg(class: DeviceClass, generation: u32, caps: Capabilities) -> Message {
        Message::Capabilities {
            class,
            generation,
            caps,
        }
    }

    fn frame(seq: u32, events: &[InputEvent]) -> Message {
        frame_in(Keyboard, seq, events)
    }

    fn frame_in(class: DeviceClass, seq: u32, events: &[InputEvent]) -> Message {
        Message::Frame {
            class,
            seq,
            events: events.to_vec(),
        }
    }

    fn ready() -> ClientKm {
        let mut c = ClientKm::new();
        c.on_message(caps_msg(Keyboard, 1, caps(&[30, 31])));
        c
    }

    const A_DOWN: InputEvent = InputEvent::key(30, KEY_DOWN);
    const A_UP: InputEvent = InputEvent::key(30, KEY_UP);
    const MOVE: InputEvent = InputEvent::new(EV_REL, 0, 4);

    #[test]
    fn capabilities_are_acked_and_create_the_device() {
        let mut c = ClientKm::new();
        let out = c.on_message(caps_msg(Pointer, 5, caps(&[30]))).unwrap();
        assert_eq!(out.class, Pointer);
        assert_eq!(
            out.reply,
            Some(Message::CapabilitiesAck {
                class: Pointer,
                generation: 5
            })
        );
        assert_eq!(out.recreate, Some(caps(&[30])));
        assert_eq!(c.capabilities(Pointer), Some(&caps(&[30])));
        assert_eq!(c.capabilities(Keyboard), None);
    }

    #[test]
    fn device_is_recreated_only_when_capabilities_grow() {
        let mut c = ready();
        // A resend, or a subset: acked, no recreate.
        for sub in [caps(&[30, 31]), caps(&[31])] {
            let out = c.on_message(caps_msg(Keyboard, 2, sub)).unwrap();
            assert_eq!(
                out.reply,
                Some(Message::CapabilitiesAck {
                    class: Keyboard,
                    generation: 2
                })
            );
            assert_eq!(out.recreate, None);
        }
        // Growth: recreated with the union, so nothing is lost.
        let out = c.on_message(caps_msg(Keyboard, 3, caps(&[32]))).unwrap();
        assert_eq!(out.recreate, Some(caps(&[30, 31, 32])));
        assert_eq!(c.capabilities(Keyboard), Some(&caps(&[30, 31, 32])));
    }

    #[test]
    fn classes_are_separate_devices() {
        let mut c = ready();
        // Another class's capabilities create its own device, and don't
        // grow the keyboard's.
        let out = c.on_message(caps_msg(Pointer, 1, caps(&[0x110]))).unwrap();
        assert_eq!(out.recreate, Some(caps(&[0x110])));
        assert_eq!(c.capabilities(Keyboard), Some(&caps(&[30, 31])));

        // Each frame plays into its own class, which tracks its own keys.
        let btn = InputEvent::key(0x110, KEY_DOWN);
        let out = c.on_message(frame_in(Pointer, 0, &[btn, MOVE])).unwrap();
        assert_eq!((out.class, out.play), (Pointer, vec![btn, MOVE]));
        let out = c.on_message(frame(1, &[A_DOWN])).unwrap();
        assert_eq!((out.class, out.play), (Keyboard, vec![A_DOWN]));
        assert_eq!(
            c.host_down(),
            [
                (Keyboard, vec![A_UP]),
                (Pointer, vec![InputEvent::key(0x110, KEY_UP)])
            ]
        );

        // A class with no device drops its frames.
        let abs = DeviceClass::Absolute(0);
        assert!(
            c.on_message(frame_in(abs, 2, &[MOVE]))
                .unwrap()
                .play
                .is_empty()
        );
    }

    #[test]
    fn recreating_a_device_forgets_its_keys() {
        let mut c = ready();
        c.on_message(caps_msg(Pointer, 1, caps(&[0x110])));
        c.on_message(frame(0, &[A_DOWN]));
        let btn = InputEvent::key(0x110, KEY_DOWN);
        c.on_message(frame_in(Pointer, 1, &[btn]));
        // The keyboard grows: its new device starts with nothing held, and
        // the pointer is untouched.
        c.on_message(caps_msg(Keyboard, 2, caps(&[32])));
        assert_eq!(
            c.host_down(),
            [(Pointer, vec![InputEvent::key(0x110, KEY_UP)])]
        );
    }

    #[test]
    fn forgotten_devices_are_created_again() {
        let mut c = ready();
        c.forget(Keyboard);
        assert_eq!(c.capabilities(Keyboard), None);
        assert!(c.on_message(frame(0, &[A_DOWN])).unwrap().play.is_empty());
        let out = c.on_message(caps_msg(Keyboard, 1, caps(&[30]))).unwrap();
        assert_eq!(out.recreate, Some(caps(&[30])));
    }

    #[test]
    fn frames_before_capabilities_are_dropped() {
        let mut c = ClientKm::new();
        let out = c.on_message(frame(0, &[A_DOWN])).unwrap();
        assert!(out.play.is_empty());
        assert!(c.host_down().is_empty());
    }

    #[test]
    fn plays_frames_and_releases_on_host_down() {
        let mut c = ready();
        assert_eq!(
            c.on_message(frame(0, &[A_DOWN, MOVE])).unwrap().play,
            [A_DOWN, MOVE]
        );
        assert_eq!(c.host_down(), [(Keyboard, vec![A_UP])]);
        assert!(c.host_down().is_empty());
        // The next session starts its sequence over.
        assert_eq!(c.on_message(frame(0, &[A_DOWN])).unwrap().play, [A_DOWN]);
    }

    #[test]
    fn stale_frames_only_release() {
        let mut c = ready();
        c.on_message(frame(0, &[A_DOWN]));
        // Frame 2 (a press of B) arrives before frame 1 (A up + motion).
        let b_down = InputEvent::key(31, KEY_DOWN);
        assert_eq!(c.on_message(frame(2, &[b_down])).unwrap().play, [b_down]);
        assert_eq!(c.on_message(frame(1, &[A_UP, MOVE])).unwrap().play, [A_UP]);
        // A stale press is dropped rather than left stuck down.
        let mut c = ready();
        c.on_message(frame(5, &[MOVE]));
        assert!(c.on_message(frame(4, &[A_DOWN])).unwrap().play.is_empty());
        assert!(
            c.on_message(frame(5, &[A_DOWN])).unwrap().play.is_empty(),
            "same seq is stale"
        );
        assert!(c.host_down().is_empty());
    }

    #[test]
    fn sequence_wraps() {
        let mut c = ready();
        c.on_message(frame(u32::MAX, &[MOVE]));
        assert_eq!(c.on_message(frame(0, &[A_DOWN])).unwrap().play, [A_DOWN]);
        assert!(is_newer(1, u32::MAX - 5));
        assert!(!is_newer(u32::MAX - 5, 1));
    }

    #[test]
    fn acks_are_unexpected() {
        assert_eq!(
            ready().on_message(Message::CapabilitiesAck {
                class: Keyboard,
                generation: 1
            }),
            None
        );
        assert_eq!(
            ready().on_message(Message::FocusAck { generation: 1 }),
            None
        );
    }

    fn focus(generation: u32, focused: bool) -> Message {
        Message::Focus {
            generation,
            focused,
        }
    }

    #[test]
    fn focus_is_acked_and_reported_when_it_changes() {
        let mut c = ready();
        assert!(!c.is_focused());
        let out = c.on_message(focus(7, true)).unwrap();
        assert_eq!(out.reply, Some(Message::FocusAck { generation: 7 }));
        assert_eq!(out.focused, Some(true));
        assert!((out.recreate.is_none() && out.play.is_empty()));
        assert!(c.is_focused());
        // A resend is acked again but changes nothing.
        let out = c.on_message(focus(7, true)).unwrap();
        assert_eq!(out.reply, Some(Message::FocusAck { generation: 7 }));
        assert_eq!(out.focused, None);
        assert_eq!(c.on_message(focus(8, false)).unwrap().focused, Some(false));
        assert!(!c.is_focused());
    }

    #[test]
    fn a_late_focus_message_is_acked_but_ignored() {
        let mut c = ready();
        c.on_message(focus(u32::MAX, true));
        // Wraps.
        c.on_message(focus(0, false));
        let out = c.on_message(focus(u32::MAX, true)).unwrap();
        assert_eq!(
            out.reply,
            Some(Message::FocusAck {
                generation: u32::MAX
            })
        );
        assert_eq!(out.focused, None);
        assert!(!c.is_focused());
    }

    #[test]
    fn focus_ends_with_the_session() {
        let mut c = ready();
        c.on_message(focus(9, true));
        c.host_down();
        assert!(!c.is_focused());
        // The next session may number from anywhere.
        assert_eq!(c.on_message(focus(1, true)).unwrap().focused, Some(true));
    }
}
