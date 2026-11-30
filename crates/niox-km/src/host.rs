//! The host side of the KM protocol, free of devices, sockets, and clocks.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use niox_config::Hotkey;

use crate::abs::AbsoluteState;
use crate::caps::Capabilities;
use crate::capture::{Captured, HotkeyCapture};
use crate::class::DeviceClass;
use crate::event::{EV_KEY, InputEvent, KEY_DOWN};
use crate::focus::{FocusRing, Target, Unavailable};
use crate::held::HeldKeys;
use crate::hotkey::Switcher;
use crate::wire::{MAX_FRAME_EVENTS, MAX_MESSAGE, Message, WireError, capabilities_len};

/// First resend delay for unacknowledged capabilities (and focus
/// messages); doubles per resend.
pub const CAPS_RESEND_INITIAL: Duration = Duration::from_millis(250);
/// Longest delay between capabilities (and focus message) resends.
pub const CAPS_RESEND_MAX: Duration = Duration::from_secs(2);

/// Something for the caller to do, produced by [`HostKm`] in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostOutput<P> {
    /// Play a frame on the host's own passthrough device for `class`
    /// (then `SYN_REPORT`).
    Local {
        class: DeviceClass,
        events: Vec<InputEvent>,
    },
    /// Send a message to a client.
    Send { peer: P, message: Message },
    /// Focus moved to a new target.
    Focus(Target<P>),
    /// The hotkey capture finished: these keys were pressed, in order.
    HotkeyCaptured(Vec<u16>),
}

/// Capabilities too large for one message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("device capabilities don't fit in one message")]
pub struct CapabilitiesTooLarge(#[source] WireError);

/// Keys held on one target, per device class.
type Held = BTreeMap<DeviceClass, HeldKeys>;

#[derive(Debug)]
struct Client<P> {
    peer: P,
    /// A session is up.
    up: bool,
    /// Keys held on this client.
    held: Held,
    /// The next frame's sequence number; restarts with each session.
    next_seq: u32,
    /// Capabilities sent but not yet acknowledged, per class.
    pending: BTreeMap<DeviceClass, Pending>,
    /// Classes acknowledged in this session.
    acked: BTreeSet<DeviceClass>,
    /// The last focus message's generation; counts across sessions.
    focus_generation: u32,
    /// The last focus message, while it's unacknowledged: whether it
    /// said focused, and when to resend it.
    focus_pending: Option<(bool, Pending)>,
}

impl<P> Client<P> {
    fn new(peer: P) -> Self {
        Self {
            peer,
            up: false,
            held: Held::new(),
            next_seq: 0,
            pending: BTreeMap::new(),
            acked: BTreeSet::new(),
            focus_generation: 0,
            focus_pending: None,
        }
    }

    /// Forgets what was sent in the last session.
    fn reset(&mut self) {
        self.held.clear();
        self.pending.clear();
        self.acked.clear();
        self.focus_pending = None;
    }
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    generation: u32,
    due: Instant,
    backoff: Duration,
}

/// The host's KM state: the hotkey, focus, which keys are held where, and
/// the capabilities exchange with each client.
///
/// The caller feeds it captured frames, each tagged with the
/// [`DeviceClass`] of the device it came from, and transport events, and
/// carries out the [`HostOutput`]s it returns. Every class has its own
/// capabilities, generation, and acknowledgment. A client joins the focus
/// cycle once it has a session *and* has acknowledged every class at
/// least once in that session (so it has a device to play each into); a
/// class added later doesn't take it out again. Whenever focus leaves a
/// target, everything held there is released, and touches in progress
/// are ended. When a client's session drops, the client releases its own
/// keys.
///
/// A client is told when focus moves to it or away from it (a
/// [`Message::Focus`], resent until acknowledged, as capabilities are),
/// so it can show whether it has focus. A new session starts without it.
///
/// Each absolute class's axis values are kept (see [`AbsoluteState`]),
/// seeded from the devices with [`HostKm::set_absolute_state`], and the
/// focused target gets them as a frame of their own before its first
/// frame in that class: when focus moves to it, and when its device
/// may have been recreated.
#[derive(Debug)]
pub struct HostKm<P> {
    switcher: Switcher,
    hotkey: Hotkey,
    /// A new hotkey waiting for the current one's keys to be released.
    next_hotkey: Option<Hotkey>,
    /// The class of the device the last key1 press came from, which is
    /// where the switcher's held-back key1 press is replayed.
    key1_class: DeviceClass,
    ring: FocusRing<P>,
    clients: Vec<Client<P>>,
    host_held: Held,
    /// Every class's capabilities. The keyboard and pointer classes are
    /// always present, even if empty, so a client always has something to
    /// acknowledge.
    caps: BTreeMap<DeviceClass, Capabilities>,
    /// Each class's generation, bumped whenever its capabilities change.
    generations: BTreeMap<DeviceClass, u32>,
    /// Each absolute class's axis values.
    absolute: BTreeMap<DeviceClass, AbsoluteState>,
    /// The absolute classes the focused target is up to date in, since
    /// focus last moved.
    synced: BTreeSet<DeviceClass>,
    capture: HotkeyCapture,
}

impl<P: Copy + Eq> HostKm<P> {
    /// `clients` in focus-cycling order (normally config order), and the
    /// captured devices' capabilities, unioned per class.
    pub fn new(
        hotkey: Hotkey,
        clients: impl IntoIterator<Item = P>,
        mut caps: BTreeMap<DeviceClass, Capabilities>,
    ) -> Result<Self, CapabilitiesTooLarge> {
        for class in [DeviceClass::Keyboard, DeviceClass::Pointer] {
            caps.entry(class).or_default();
        }
        for c in caps.values() {
            check_caps(c)?;
        }
        let generations = caps.keys().map(|&class| (class, 1)).collect();
        let absolute = caps
            .iter()
            .filter(|(class, _)| matches!(class, DeviceClass::Absolute(_)))
            .map(|(&class, c)| (class, AbsoluteState::new(c)))
            .collect();
        let ring = FocusRing::new(clients);
        let clients = ring.clients().map(Client::new).collect();
        Ok(Self {
            switcher: Switcher::new(hotkey),
            hotkey,
            next_hotkey: None,
            key1_class: DeviceClass::Keyboard,
            ring,
            clients,
            host_held: Held::new(),
            caps,
            generations,
            absolute,
            synced: BTreeSet::new(),
            capture: HotkeyCapture::new(),
        })
    }

    pub fn focus(&self) -> Target<P> {
        self.ring.focused()
    }

    /// The hotkey in effect (see [`HostKm::set_hotkey`]).
    pub fn hotkey(&self) -> Hotkey {
        self.hotkey
    }

    /// Changes the focus-switch hotkey. If one of the current hotkey's
    /// keys is held, the change waits until both are released, so a
    /// half-finished press is never judged by the new hotkey.
    pub fn set_hotkey(&mut self, hotkey: Hotkey) {
        self.next_hotkey = Some(hotkey);
        self.apply_hotkey();
    }

    fn apply_hotkey(&mut self) {
        if self.switcher.is_idle()
            && let Some(hotkey) = self.next_hotkey.take()
        {
            self.hotkey = hotkey;
            self.switcher = Switcher::new(hotkey);
        }
    }

    /// Starts capturing the next key combination pressed (see
    /// [`HotkeyCapture`]): until it's done, keys pressed reach no target
    /// and can't switch focus. When every key pressed is up again, a
    /// [`HostOutput::HotkeyCaptured`] reports them. Does nothing to a
    /// capture already running.
    pub fn start_hotkey_capture(&mut self) {
        self.capture.start();
    }

    /// Stops a hotkey capture without a result (e.g. it timed out).
    pub fn cancel_hotkey_capture(&mut self) {
        self.capture.cancel();
    }

    pub fn is_capturing_hotkey(&self) -> bool {
        self.capture.is_running()
    }

    /// Replaces the configured clients (after a config reload), in their
    /// new cycling order, with whether each one's session is up now.
    ///
    /// A removed client that has focus first gets releases for everything
    /// held on it, and focus returns to the host. A new client whose
    /// session is up starts the capabilities exchange at once, as on
    /// [`HostKm::peer_up`]; one that isn't waits for it. Clients kept
    /// carry on as they were.
    pub fn set_clients(
        &mut self,
        clients: impl IntoIterator<Item = (P, bool)>,
        now: Instant,
        out: &mut Vec<HostOutput<P>>,
    ) {
        let clients: Vec<(P, bool)> = clients.into_iter().collect();
        let focus = self.focus();
        if let Target::Client(peer) = focus
            && !clients.iter().any(|&(p, _)| p == peer)
        {
            self.release(focus, out);
        }
        // A removed client is still known here, so it's told once (with no
        // resends) that focus left it.
        if let Some(new) = self.ring.set_clients(clients.iter().map(|&(p, _)| p)) {
            self.focus_moved(focus, new, now, out);
        }

        let mut old = std::mem::take(&mut self.clients);
        for peer in self.ring.clients().collect::<Vec<_>>() {
            match old.iter().position(|c| c.peer == peer) {
                Some(i) => self.clients.push(old.swap_remove(i)),
                None => {
                    self.clients.push(Client::new(peer));
                    if clients.iter().any(|&(p, up)| p == peer && up) {
                        self.peer_up(peer, now, out);
                    }
                }
            }
        }
    }

    /// The capabilities clients are sent, per class.
    pub fn capabilities(&self) -> &BTreeMap<DeviceClass, Capabilities> {
        &self.caps
    }

    /// The host's own passthrough device for `class` was destroyed and
    /// recreated (e.g. to cover a newly plugged-in device), which released
    /// everything held on it. Forgets those keys, so their repeats and
    /// releases don't reach the new device without a press.
    pub fn local_device_replaced(&mut self, class: DeviceClass) {
        self.host_held.remove(&class);
        if self.focus() == Target::Host {
            self.synced.remove(&class);
        }
    }

    /// A device in absolute class `class` was grabbed, or its events were
    /// lost: `events` set its axes to their current values (as
    /// [`AbsoluteState::apply`] takes them). The focused target is
    /// brought up to date before its next frame in the class. Ignored for
    /// other classes.
    pub fn set_absolute_state(&mut self, class: DeviceClass, events: &[InputEvent]) {
        if let Some(state) = self.absolute.get_mut(&class) {
            for ev in events {
                state.apply(ev);
            }
            self.synced.remove(&class);
        }
    }

    /// Clients ready to take focus (connected, with their devices), in
    /// order, including any skipped in the hotkey's cycle.
    pub fn ready_clients(&self) -> impl Iterator<Item = P> + '_ {
        self.ring.available()
    }

    /// Marks a configured client skipped (or not) in the hotkey's focus
    /// cycle. Explicit [`HostKm::set_focus`] still reaches it.
    pub fn set_skipped(&mut self, peer: P, skipped: bool) {
        self.ring.set_skipped(peer, skipped);
    }

    /// Whether `peer` is marked skipped in the hotkey's focus cycle.
    pub fn is_skipped(&self, peer: P) -> bool {
        self.ring.is_skipped(peer)
    }

    /// Whether `peer` is ready to take focus and not skipped in the
    /// hotkey's cycle.
    pub fn in_focus_cycle(&self, peer: P) -> bool {
        self.ring.is_in_cycle(peer)
    }

    /// Processes one frame captured from a device in `class`: the events
    /// up to a `SYN_REPORT` (boundaries, if included, are ignored).
    pub fn process_frame(
        &mut self,
        class: DeviceClass,
        frame: &[InputEvent],
        now: Instant,
        out: &mut Vec<HostOutput<P>>,
    ) {
        let mut current = Vec::with_capacity(frame.len() + 1);
        for ev in frame.iter().filter(|ev| !ev.is_frame_boundary()) {
            match self.capture.process(ev) {
                Captured::Pass => {}
                Captured::Swallow => continue,
                Captured::Done(keys) => {
                    out.push(HostOutput::HotkeyCaptured(keys));
                    continue;
                }
            }
            let key1 = self.switcher.key1_press().code;
            let decision = self.switcher.process(ev);
            if decision.press_key1_first {
                // The held-back press goes to the device key1 is on, so
                // its release (from that device) finds it there.
                let press = self.switcher.key1_press();
                let (focus, key1_class) = (self.focus(), self.key1_class);
                if self.held_mut(focus, key1_class).filter(&press) {
                    if key1_class == class {
                        current.push(press);
                    } else {
                        self.emit(focus, key1_class, vec![press], out);
                    }
                }
            }
            if ev.kind == EV_KEY && ev.code == key1 && ev.value == KEY_DOWN {
                self.key1_class = class;
            }
            if decision.forward && self.held_mut(self.focus(), class).filter(ev) {
                current.push(*ev);
            }
            if decision.switch {
                let old = self.focus();
                self.emit(old, class, std::mem::take(&mut current), out);
                if let Some(new) = self.ring.advance() {
                    self.release(old, out);
                    self.focus_moved(old, new, now, out);
                }
            }
            if self.next_hotkey.is_some() {
                self.apply_hotkey();
            }
        }
        self.emit(self.focus(), class, current, out);
        if let Some(state) = self.absolute.get_mut(&class) {
            for ev in frame {
                state.apply(ev);
            }
        }
    }

    /// Moves focus to `target` (e.g. on a `nioxctl focus` request).
    pub fn set_focus(
        &mut self,
        target: Target<P>,
        now: Instant,
        out: &mut Vec<HostOutput<P>>,
    ) -> Result<(), Unavailable> {
        let old = self.focus();
        if let Some(new) = self.ring.focus(target)? {
            self.release(old, out);
            self.focus_moved(old, new, now, out);
        }
        Ok(())
    }

    /// A session with `peer` came up: start sending it every class's
    /// capabilities. Peers that aren't configured clients are ignored.
    pub fn peer_up(&mut self, peer: P, now: Instant, out: &mut Vec<HostOutput<P>>) {
        let Some(c) = self.client_mut(peer) else {
            return;
        };
        c.next_seq = 0;
        c.reset();
        // Down always precedes a replacement Up, but don't rely on it: a
        // new session has no devices until it acknowledges, so the client
        // leaves the focus cycle (and focus, if it had it) until then. The
        // new session starts without focus, so it isn't told (it's marked
        // up only after).
        c.up = false;
        let old = self.focus();
        if let Some(new) = self.ring.set_available(peer, false) {
            self.focus_moved(old, new, now, out);
        }
        if let Some(c) = self.client_mut(peer) {
            c.up = true;
        }
        let classes: Vec<DeviceClass> = self.caps.keys().copied().collect();
        for class in classes {
            self.send_caps(peer, class, now, CAPS_RESEND_INITIAL, out);
        }
    }

    /// The session with `peer` is gone. If it had focus, focus returns to
    /// the host. Nothing is sent: the client releases its own keys.
    pub fn peer_down(&mut self, peer: P, now: Instant, out: &mut Vec<HostOutput<P>>) {
        let Some(c) = self.client_mut(peer) else {
            return;
        };
        c.up = false;
        c.reset();
        let old = self.focus();
        if let Some(new) = self.ring.set_available(peer, false) {
            self.focus_moved(old, new, now, out);
        }
    }

    /// Handles a message from a client. Only acknowledgments are expected;
    /// anything else is returned as an error for the caller to log.
    pub fn on_message(&mut self, peer: P, message: &Message) -> Result<(), UnexpectedMessage> {
        if let &Message::FocusAck { generation } = message {
            let c = self.client_mut(peer).ok_or(UnexpectedMessage)?;
            if c.focus_pending
                .is_some_and(|(_, p)| p.generation == generation)
            {
                c.focus_pending = None;
            }
            return Ok(());
        }
        let &Message::CapabilitiesAck { class, generation } = message else {
            return Err(UnexpectedMessage);
        };
        if !self.caps.contains_key(&class) {
            return Err(UnexpectedMessage);
        }
        let Some(i) = self.clients.iter().position(|c| c.peer == peer) else {
            return Err(UnexpectedMessage);
        };
        let c = &mut self.clients[i];
        if !c.up {
            return Ok(());
        }
        if c.pending
            .get(&class)
            .is_some_and(|p| p.generation == generation)
        {
            c.pending.remove(&class);
        }
        // Any ack from this session means the client has that device. It
        // may be a new one, which needs bringing up to date.
        c.acked.insert(class);
        if self.ring.focused() == Target::Client(peer) {
            self.synced.remove(&class);
        }
        if self.caps.keys().all(|class| c.acked.contains(class)) {
            self.ring.set_available(peer, true);
        }
        Ok(())
    }

    /// The captured devices in `class` changed. If its capabilities
    /// differ, the new set is sent to every connected client (which
    /// recreates that device only if they grew).
    pub fn set_capabilities(
        &mut self,
        class: DeviceClass,
        caps: Capabilities,
        now: Instant,
        out: &mut Vec<HostOutput<P>>,
    ) -> Result<(), CapabilitiesTooLarge> {
        if self.caps.get(&class) == Some(&caps) {
            return Ok(());
        }
        check_caps(&caps)?;
        if matches!(class, DeviceClass::Absolute(_)) {
            self.absolute.entry(class).or_default().reshape(&caps);
            self.synced.remove(&class);
        }
        self.caps.insert(class, caps);
        let generation = self.generations.entry(class).or_insert(0);
        *generation = generation.wrapping_add(1);
        let peers: Vec<P> = self
            .clients
            .iter()
            .filter(|c| c.up)
            .map(|c| c.peer)
            .collect();
        for peer in peers {
            self.send_caps(peer, class, now, CAPS_RESEND_INITIAL, out);
        }
        Ok(())
    }

    /// Resends any capabilities or focus message whose acknowledgment is
    /// overdue.
    pub fn poll(&mut self, now: Instant, out: &mut Vec<HostOutput<P>>) {
        let due: Vec<(P, DeviceClass, Duration)> = self
            .clients
            .iter()
            .flat_map(|c| {
                c.pending
                    .iter()
                    .filter(move |(_, p)| p.due <= now)
                    .map(|(&class, p)| (c.peer, class, p.backoff))
            })
            .collect();
        for (peer, class, backoff) in due {
            let next = (backoff * 2).min(CAPS_RESEND_MAX);
            self.send_caps(peer, class, now, next, out);
        }
        for c in &mut self.clients {
            if let Some((focused, p)) = &mut c.focus_pending
                && p.due <= now
            {
                p.backoff = (p.backoff * 2).min(CAPS_RESEND_MAX);
                p.due = now + p.backoff;
                out.push(HostOutput::Send {
                    peer: c.peer,
                    message: Message::Focus {
                        generation: p.generation,
                        focused: *focused,
                    },
                });
            }
        }
    }

    /// When [`HostKm::poll`] next has work, if ever.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.clients
            .iter()
            .flat_map(|c| {
                c.pending
                    .values()
                    .chain(c.focus_pending.as_ref().map(|(_, p)| p))
                    .map(|p| p.due)
            })
            .min()
    }

    fn send_caps(
        &mut self,
        peer: P,
        class: DeviceClass,
        now: Instant,
        backoff: Duration,
        out: &mut Vec<HostOutput<P>>,
    ) {
        let (Some(caps), Some(&generation)) = (self.caps.get(&class), self.generations.get(&class))
        else {
            return;
        };
        let caps = caps.clone();
        if let Some(c) = self.client_mut(peer) {
            c.pending.insert(
                class,
                Pending {
                    generation,
                    due: now + backoff,
                    backoff,
                },
            );
            out.push(HostOutput::Send {
                peer,
                message: Message::Capabilities {
                    class,
                    generation,
                    caps,
                },
            });
        }
    }

    /// Releases everything held on `target` (the focused one, about to
    /// lose focus), on every device, and ends the touches in progress on
    /// the absolute devices it's up to date in.
    fn release(&mut self, target: Target<P>, out: &mut Vec<HostOutput<P>>) {
        let mut releases: BTreeMap<DeviceClass, Vec<InputEvent>> = match self.held_all(target) {
            Some(held) => held
                .iter_mut()
                .map(|(&class, keys)| (class, keys.release_all()))
                .collect(),
            None => BTreeMap::new(),
        };
        for &class in &self.synced {
            if let Some(state) = self.absolute.get(&class) {
                releases
                    .entry(class)
                    .or_default()
                    .extend(state.end_touches());
            }
        }
        for (class, events) in releases {
            self.emit(target, class, events, out);
        }
    }

    /// Focus has moved from `old` to `new` (after [`HostKm::release`] on
    /// `old`, if it had any): `new` isn't up to date in any absolute
    /// class yet, and clients among them are told.
    fn focus_moved(
        &mut self,
        old: Target<P>,
        new: Target<P>,
        now: Instant,
        out: &mut Vec<HostOutput<P>>,
    ) {
        self.synced.clear();
        out.push(HostOutput::Focus(new));
        if let Target::Client(peer) = old
            && old != new
        {
            self.tell_focus(peer, false, now, out);
        }
        if let Target::Client(peer) = new {
            self.tell_focus(peer, true, now, out);
        }
    }

    /// Tells `peer` whether it has focus, if its session is up.
    fn tell_focus(&mut self, peer: P, focused: bool, now: Instant, out: &mut Vec<HostOutput<P>>) {
        let Some(c) = self.client_mut(peer).filter(|c| c.up) else {
            return;
        };
        c.focus_generation = c.focus_generation.wrapping_add(1);
        let generation = c.focus_generation;
        c.focus_pending = Some((
            focused,
            Pending {
                generation,
                due: now + CAPS_RESEND_INITIAL,
                backoff: CAPS_RESEND_INITIAL,
            },
        ));
        out.push(HostOutput::Send {
            peer,
            message: Message::Focus {
                generation,
                focused,
            },
        });
    }

    fn emit(
        &mut self,
        target: Target<P>,
        class: DeviceClass,
        events: Vec<InputEvent>,
        out: &mut Vec<HostOutput<P>>,
    ) {
        if events.is_empty() {
            return;
        }
        // Only the focused target is ever sent frames, apart from the
        // releases as focus leaves it, by which time it's up to date.
        if let Some(state) = self.absolute.get(&class)
            && self.synced.insert(class)
        {
            let sync = state.sync();
            self.send_frame(target, class, sync, out);
        }
        self.send_frame(target, class, events, out);
    }

    fn send_frame(
        &mut self,
        target: Target<P>,
        class: DeviceClass,
        events: Vec<InputEvent>,
        out: &mut Vec<HostOutput<P>>,
    ) {
        if events.is_empty() {
            return;
        }
        match target {
            Target::Host => out.push(HostOutput::Local { class, events }),
            Target::Client(peer) => {
                let Some(c) = self.client_mut(peer) else {
                    return;
                };
                for chunk in events.chunks(MAX_FRAME_EVENTS) {
                    let seq = c.next_seq;
                    c.next_seq = seq.wrapping_add(1);
                    out.push(HostOutput::Send {
                        peer,
                        message: Message::Frame {
                            class,
                            seq,
                            events: chunk.to_vec(),
                        },
                    });
                }
            }
        }
    }

    fn held_all(&mut self, target: Target<P>) -> Option<&mut Held> {
        match target {
            Target::Client(peer) => self.client_mut(peer).map(|c| &mut c.held),
            Target::Host => Some(&mut self.host_held),
        }
    }

    fn held_mut(&mut self, target: Target<P>, class: DeviceClass) -> &mut HeldKeys {
        // Focus is only ever on a configured client.
        let held = match target {
            Target::Client(peer) => match self.clients.iter().position(|c| c.peer == peer) {
                Some(i) => &mut self.clients[i].held,
                None => &mut self.host_held,
            },
            Target::Host => &mut self.host_held,
        };
        held.entry(class).or_default()
    }

    fn client_mut(&mut self, peer: P) -> Option<&mut Client<P>> {
        self.clients.iter_mut().find(|c| c.peer == peer)
    }
}

fn check_caps(caps: &Capabilities) -> Result<(), CapabilitiesTooLarge> {
    let len = capabilities_len(caps);
    if len > MAX_MESSAGE {
        return Err(CapabilitiesTooLarge(WireError::TooLarge(len)));
    }
    Ok(())
}

/// A client sent something other than a capabilities acknowledgment (or
/// one for a class there isn't), or a peer that isn't a configured client
/// sent anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unexpected KM message from a client")]
pub struct UnexpectedMessage;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EV_KEY, EV_MSC, EV_REL, EV_SYN, KEY_DOWN, KEY_REPEAT, KEY_UP, SYN_REPORT};

    use DeviceClass::{Keyboard, Pointer};
    use HostOutput::{Focus, Send};
    use Target::{Client, Host};

    const META: u16 = 125;
    const GRAVE: u16 = 41;
    const A: u16 = 30;
    const SHIFT: u16 = 42;

    fn key(code: u16, value: i32) -> InputEvent {
        InputEvent::key(code, value)
    }

    const BTN_LEFT: u16 = 0x110;

    fn caps() -> Capabilities {
        let mut c = Capabilities::new();
        c.insert(EV_KEY, A).unwrap();
        c
    }

    fn keyboard_only(caps: Capabilities) -> BTreeMap<DeviceClass, Capabilities> {
        BTreeMap::from([(Keyboard, caps)])
    }

    /// Playing `events` on the host's passthrough keyboard.
    #[allow(non_snake_case)]
    fn Local(events: Vec<InputEvent>) -> HostOutput<char> {
        local(Keyboard, events)
    }

    fn local(class: DeviceClass, events: Vec<InputEvent>) -> HostOutput<char> {
        HostOutput::Local { class, events }
    }

    fn ack(class: DeviceClass, generation: u32) -> Message {
        Message::CapabilitiesAck { class, generation }
    }

    struct Rig {
        km: HostKm<char>,
        now: Instant,
    }

    impl Rig {
        fn new(clients: &[char]) -> Self {
            let hotkey = Hotkey {
                key1: META,
                key2: Some(GRAVE),
            };
            Self {
                km: HostKm::new(hotkey, clients.iter().copied(), keyboard_only(caps())).unwrap(),
                now: Instant::now(),
            }
        }

        /// Brings `peer` up and acks its capabilities.
        fn connect(&mut self, peer: char) {
            let mut out = vec![];
            self.km.peer_up(peer, self.now, &mut out);
            assert_eq!(
                self.ack_all(&out),
                [Keyboard, Pointer],
                "expected caps for each class"
            );
        }

        /// Acks every capabilities message in `out`, returning their
        /// classes.
        fn ack_all(&mut self, out: &[HostOutput<char>]) -> Vec<DeviceClass> {
            let mut classes = vec![];
            for o in out {
                if let Send {
                    peer,
                    message:
                        Message::Capabilities {
                            class, generation, ..
                        },
                } = o
                {
                    self.km
                        .on_message(*peer, &ack(*class, *generation))
                        .unwrap();
                    classes.push(*class);
                }
            }
            classes
        }

        fn frame(&mut self, events: &[InputEvent]) -> Vec<HostOutput<char>> {
            self.frame_in(Keyboard, events)
        }

        fn frame_in(&mut self, class: DeviceClass, events: &[InputEvent]) -> Vec<HostOutput<char>> {
            let mut out = vec![];
            self.km.process_frame(class, events, self.now, &mut out);
            no_focus_messages(out)
        }

        fn press(&mut self, code: u16) -> Vec<HostOutput<char>> {
            self.frame(&[key(code, KEY_DOWN)])
        }

        fn release(&mut self, code: u16) -> Vec<HostOutput<char>> {
            self.frame(&[key(code, KEY_UP)])
        }

        /// The full hotkey; returns everything it produced.
        fn hotkey(&mut self) -> Vec<HostOutput<char>> {
            let mut out = vec![];
            for (code, value) in [(META, 1), (GRAVE, 1), (GRAVE, 0), (META, 0)] {
                out.extend(self.frame(&[key(code, value)]));
            }
            out
        }
    }

    /// `out` without the focus messages to clients, which most tests
    /// aren't about.
    fn no_focus_messages(mut out: Vec<HostOutput<char>>) -> Vec<HostOutput<char>> {
        out.retain(|o| {
            !matches!(
                o,
                Send {
                    message: Message::Focus { .. },
                    ..
                }
            )
        });
        out
    }

    /// The focus messages in `out`: to whom, and whether focused.
    fn focus_messages(out: &[HostOutput<char>]) -> Vec<(char, bool)> {
        out.iter()
            .filter_map(|o| match o {
                Send {
                    peer,
                    message: Message::Focus { focused, .. },
                } => Some((*peer, *focused)),
                _ => None,
            })
            .collect()
    }

    /// Strips sequence numbers, for comparing frames sent to clients.
    fn sent(out: &[HostOutput<char>]) -> Vec<(char, Vec<InputEvent>)> {
        out.iter()
            .filter_map(|o| match o {
                Send {
                    peer,
                    message: Message::Frame { events, .. },
                } => Some((*peer, events.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn host_focus_plays_locally() {
        let mut r = Rig::new(&['a']);
        let ev = [
            InputEvent::new(EV_MSC, 4, 0x70004),
            key(A, KEY_DOWN),
            InputEvent::new(EV_SYN, SYN_REPORT, 0),
        ];
        assert_eq!(r.frame(&ev), [Local(ev[..2].to_vec())]);
    }

    #[test]
    fn hotkey_cycles_ready_clients_only() {
        let mut r = Rig::new(&['a', 'b', 'c']);
        r.connect('a');
        r.connect('c');
        // 'b' is up but hasn't acked capabilities: not in the cycle yet.
        r.km.peer_up('b', r.now, &mut vec![]);

        assert_eq!(r.hotkey(), [Focus(Client('a'))]);
        assert_eq!(r.hotkey(), [Focus(Client('c'))]);
        assert_eq!(r.hotkey(), [Focus(Host)]);
        assert_eq!(r.km.ready_clients().collect::<Vec<_>>(), ['a', 'c']);
    }

    #[test]
    fn a_hotkey_capture_swallows_keys_and_never_switches() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.km.start_hotkey_capture();
        // The current hotkey is captured rather than switching focus.
        assert_eq!(r.hotkey(), [HostOutput::HotkeyCaptured(vec![META, GRAVE])]);
        assert!(!r.km.is_capturing_hotkey());
        assert_eq!(r.km.focus(), Host);
        // Then it switches again.
        assert_eq!(r.hotkey(), [Focus(Client('a'))]);
    }

    #[test]
    fn a_hotkey_capture_lets_held_keys_and_other_events_through() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.hotkey();
        r.press(A);
        r.km.start_hotkey_capture();
        let wheel = InputEvent::new(EV_REL, 8, 1);
        assert_eq!(sent(&r.frame_in(Pointer, &[wheel])), [('a', vec![wheel])]);
        // A was down before: its release reaches the client.
        assert_eq!(sent(&r.release(A)), [('a', vec![key(A, KEY_UP)])]);
        assert!(r.km.is_capturing_hotkey());
        assert_eq!(r.press(SHIFT), []);
        assert_eq!(r.release(SHIFT), [HostOutput::HotkeyCaptured(vec![SHIFT])]);
    }

    #[test]
    fn a_cancelled_hotkey_capture_still_swallows_its_releases() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.km.start_hotkey_capture();
        r.press(META);
        r.km.cancel_hotkey_capture();
        // Neither the switcher nor the host sees META's release.
        assert_eq!(r.release(META), []);
        assert_eq!(r.hotkey(), [Focus(Client('a'))]);
    }

    #[test]
    fn new_hotkey_waits_for_the_old_ones_keys_to_be_released() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        // Changed mid-press: the old hotkey still completes.
        r.press(META);
        r.km.set_hotkey(Hotkey {
            key1: SHIFT,
            key2: None,
        });
        assert_eq!(r.km.hotkey().key1, META);
        r.press(GRAVE);
        r.release(GRAVE);
        assert_eq!(r.release(META), [Focus(Client('a'))]);
        assert_eq!(r.km.hotkey().key1, SHIFT);

        // Now Shift alone switches, and Meta+Grave is ordinary typing.
        assert_eq!(r.press(SHIFT), []);
        assert_eq!(r.release(SHIFT), [Focus(Host)]);
        let typed: Vec<_> = r
            .hotkey()
            .into_iter()
            .filter(|o| matches!(o, Focus(_)))
            .collect();
        assert!(typed.is_empty());
    }

    #[test]
    fn replayed_key1_uses_the_old_hotkey_when_it_changes_on_release() {
        let mut r = Rig::new(&['a']);
        r.press(META);
        r.km.set_hotkey(Hotkey {
            key1: SHIFT,
            key2: None,
        });
        // Meta alone, released: its held-back press is replayed as Meta.
        assert_eq!(
            r.release(META),
            [Local(vec![key(META, KEY_DOWN), key(META, KEY_UP)])]
        );
        assert_eq!(r.km.hotkey().key1, SHIFT);
    }

    #[test]
    fn set_clients_releases_a_removed_focused_client() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        r.connect('b');
        r.hotkey();
        r.press(A);
        let mut out = vec![];
        r.km.set_clients([('b', true)], r.now, &mut out);
        assert_eq!(sent(&out), [('a', vec![key(A, KEY_UP)])]);
        assert!(out.contains(&Focus(Host)));
        // Told once that focus left it, and never again.
        assert_eq!(focus_messages(&out), [('a', false)]);
        assert_eq!(r.km.next_deadline(), None);
        assert_eq!(r.km.ready_clients().collect::<Vec<_>>(), ['b']);
        // 'a' is gone: its messages and events are ignored.
        assert!(r.km.on_message('a', &ack(Keyboard, 1)).is_err());
    }

    #[test]
    fn set_clients_adds_and_reorders_keeping_sessions() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        r.connect('b');
        r.hotkey();
        assert_eq!(r.km.focus(), Client('a'));

        // 'c' is already up (its session survived, or it connected for
        // another reason): it gets capabilities at once. 'd' isn't.
        let mut out = vec![];
        r.km.set_clients(
            [('c', true), ('b', true), ('a', true), ('d', false)],
            r.now,
            &mut out,
        );
        assert!(
            out.iter().all(|o| matches!(
                o,
                Send {
                    peer: 'c',
                    message: Message::Capabilities { .. },
                }
            )),
            "expected caps for 'c' only, got {out:?}"
        );
        assert_eq!(r.km.focus(), Client('a'));
        assert_eq!(r.ack_all(&out), [Keyboard, Pointer]);
        // The cycle follows the new order: a → host → c → b → a.
        assert_eq!(r.hotkey(), [Focus(Host)]);
        assert_eq!(r.hotkey(), [Focus(Client('c'))]);
        assert_eq!(r.hotkey(), [Focus(Client('b'))]);
        assert_eq!(r.hotkey(), [Focus(Client('a'))]);
        r.km.peer_up('d', r.now, &mut vec![]);
        assert!(r.km.next_deadline().is_some());
    }

    #[test]
    fn hotkey_with_no_clients_is_swallowed() {
        let mut r = Rig::new(&['a']);
        assert!(r.hotkey().is_empty());
        assert_eq!(r.km.focus(), Host);
    }

    #[test]
    fn client_focus_sends_numbered_frames() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.hotkey();
        let out = [r.press(A), r.release(A)].concat();
        assert_eq!(
            out,
            [
                Send {
                    peer: 'a',
                    message: Message::Frame {
                        class: Keyboard,
                        seq: 0,
                        events: vec![key(A, KEY_DOWN)]
                    }
                },
                Send {
                    peer: 'a',
                    message: Message::Frame {
                        class: Keyboard,
                        seq: 1,
                        events: vec![key(A, KEY_UP)]
                    }
                },
            ]
        );
    }

    #[test]
    fn keys_held_across_a_switch_are_released_on_the_old_target() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        // Shift held on the host, then switch to 'a'.
        assert_eq!(r.press(SHIFT), [Local(vec![key(SHIFT, KEY_DOWN)])]);
        assert_eq!(
            r.hotkey(),
            [Local(vec![key(SHIFT, KEY_UP)]), Focus(Client('a'))]
        );
        // The rest of Shift's life doesn't leak into 'a'.
        assert!(r.frame(&[key(SHIFT, KEY_REPEAT)]).is_empty());
        assert!(r.release(SHIFT).is_empty());

        // And the other way: held on 'a', released there when leaving.
        r.press(A);
        let out = r.hotkey();
        assert_eq!(sent(&out), [('a', vec![key(A, KEY_UP)])]);
        assert_eq!(out.last(), Some(&Focus(Host)));
        assert!(r.release(A).is_empty());
    }

    #[test]
    fn replayed_key1_is_released_when_hotkey_follows_a_shortcut() {
        // Meta+A, then Meta+Grave while Meta stays down: the replayed Meta
        // press went to the host, so the switch releases it there.
        let mut r = Rig::new(&['a']);
        r.connect('a');
        assert!(r.press(META).is_empty());
        assert_eq!(
            r.press(A),
            [Local(vec![key(META, KEY_DOWN), key(A, KEY_DOWN)])]
        );
        r.release(A);
        r.press(GRAVE);
        r.release(GRAVE);
        assert_eq!(
            r.release(META),
            [Local(vec![key(META, KEY_UP)]), Focus(Client('a'))]
        );
    }

    #[test]
    fn switch_mid_frame_splits_the_frame() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.press(META);
        r.press(GRAVE);
        r.release(GRAVE);
        let mv = InputEvent::new(EV_REL, 0, 3);
        let out = r.frame(&[mv, key(META, KEY_UP), mv]);
        assert_eq!(out[0], Local(vec![mv]));
        assert_eq!(out[1], Focus(Client('a')));
        assert_eq!(sent(&out[2..]), [('a', vec![mv])]);
    }

    #[test]
    fn long_frames_are_chunked() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.hotkey();
        let mv = InputEvent::new(EV_REL, 0, 1);
        let out = r.frame(&vec![mv; MAX_FRAME_EVENTS + 1]);
        let seqs: Vec<(u32, usize)> = out
            .iter()
            .map(|o| match o {
                Send {
                    message: Message::Frame { seq, events, .. },
                    ..
                } => (*seq, events.len()),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(seqs, [(0, MAX_FRAME_EVENTS), (1, 1)]);
    }

    #[test]
    fn focused_client_dropping_returns_focus_to_host() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        r.connect('b');
        r.hotkey();
        r.press(A); // held on 'a'
        let mut out = vec![];
        r.km.peer_down('a', r.now, &mut out);
        // Nothing is sent to a peer that's gone; it releases its own keys.
        assert_eq!(out, [Focus(Host)]);
        assert_eq!(r.hotkey(), [Focus(Client('b'))]);
        assert_eq!(r.hotkey(), [Focus(Host)]);
    }

    #[test]
    fn unfocused_client_dropping_keeps_focus() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        r.connect('b');
        r.hotkey();
        r.hotkey(); // 'b'
        let mut out = vec![];
        r.km.peer_down('a', r.now, &mut out);
        assert!(out.is_empty());
        assert_eq!(r.km.focus(), Client('b'));
    }

    #[test]
    fn reconnect_restarts_sequence_and_held_state() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.hotkey();
        r.press(A);
        r.km.peer_down('a', r.now, &mut vec![]);
        r.connect('a');
        r.hotkey();
        // A is still physically down; its release doesn't reach the new
        // session, which never saw the press.
        assert!(r.release(A).is_empty());
        let out = r.press(A);
        assert!(matches!(
            &out[..],
            [Send {
                message: Message::Frame { seq: 0, .. },
                ..
            }]
        ));
    }

    #[test]
    fn explicit_focus() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('b');
        let mut out = vec![];
        assert_eq!(
            r.km.set_focus(Client('a'), r.now, &mut out),
            Err(Unavailable)
        );
        r.press(SHIFT);
        r.km.set_focus(Client('b'), r.now, &mut out).unwrap();
        assert_eq!(
            out,
            [
                Local(vec![key(SHIFT, KEY_UP)]),
                Focus(Client('b')),
                Send {
                    peer: 'b',
                    message: Message::Focus {
                        generation: 1,
                        focused: true
                    }
                }
            ]
        );
        out.clear();
        r.km.set_focus(Client('b'), r.now, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn capabilities_resend_with_backoff_until_acked() {
        let mut r = Rig::new(&['a']);
        let t0 = r.now;
        let mut out = vec![];
        r.km.peer_up('a', t0, &mut out);
        assert_eq!(out.len(), 2, "one per class");
        assert_eq!(r.km.next_deadline(), Some(t0 + CAPS_RESEND_INITIAL));

        // Nothing due yet.
        out.clear();
        r.km.poll(t0 + CAPS_RESEND_INITIAL / 2, &mut out);
        assert!(out.is_empty());

        // Resends at 250ms, then 500ms, 1s, 2s, 2s... after each.
        let mut t = t0;
        let mut gaps = vec![];
        while gaps.len() < 6 {
            let due = r.km.next_deadline().unwrap();
            gaps.push(due - t);
            t = due;
            out.clear();
            r.km.poll(t, &mut out);
            assert!(matches!(
                &out[..],
                [
                    Send {
                        message: Message::Capabilities {
                            class: Keyboard,
                            generation: 1,
                            ..
                        },
                        ..
                    },
                    Send {
                        message: Message::Capabilities {
                            class: Pointer,
                            generation: 1,
                            ..
                        },
                        ..
                    }
                ]
            ));
        }
        let ms = |n| Duration::from_millis(n);
        assert_eq!(
            gaps,
            [ms(250), ms(500), ms(1000), ms(2000), ms(2000), ms(2000)]
        );

        // Not ready until every class is acked.
        r.km.on_message('a', &ack(Pointer, 1)).unwrap();
        assert_eq!(r.km.ready_clients().count(), 0);
        out.clear();
        r.km.poll(t + CAPS_RESEND_MAX, &mut out);
        assert_eq!(out.len(), 1, "only the keyboard is still resent");
        r.km.on_message('a', &ack(Keyboard, 1)).unwrap();
        assert_eq!(r.km.next_deadline(), None);
        assert_eq!(r.km.ready_clients().collect::<Vec<_>>(), ['a']);
    }

    #[test]
    fn peer_down_stops_resends() {
        let mut r = Rig::new(&['a']);
        r.km.peer_up('a', r.now, &mut vec![]);
        r.km.peer_down('a', r.now, &mut vec![]);
        assert_eq!(r.km.next_deadline(), None);
        // A late ack from the dead session doesn't make it ready.
        r.km.on_message('a', &ack(Keyboard, 1)).unwrap();
        r.km.on_message('a', &ack(Pointer, 1)).unwrap();
        assert_eq!(r.km.ready_clients().count(), 0);
    }

    #[test]
    fn changed_capabilities_go_to_connected_clients() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        let mut out = vec![];
        r.km.set_capabilities(Keyboard, caps(), r.now, &mut out)
            .unwrap();
        assert!(out.is_empty(), "unchanged capabilities aren't resent");

        let mut bigger = caps();
        bigger.insert(EV_KEY, SHIFT).unwrap();
        r.km.set_capabilities(Keyboard, bigger.clone(), r.now, &mut out)
            .unwrap();
        assert_eq!(
            out,
            [Send {
                peer: 'a',
                message: Message::Capabilities {
                    class: Keyboard,
                    generation: 2,
                    caps: bigger
                }
            }]
        );
        // A late ack for the old generation, or another class's ack,
        // leaves the new one pending.
        r.km.on_message('a', &ack(Keyboard, 1)).unwrap();
        r.km.on_message('a', &ack(Pointer, 2)).unwrap();
        assert!(r.km.next_deadline().is_some());
        r.km.on_message('a', &ack(Keyboard, 2)).unwrap();
        assert_eq!(r.km.next_deadline(), None);
    }

    #[test]
    fn replacing_the_local_device_forgets_host_keys() {
        let mut r = Rig::new(&['a']);
        assert_eq!(r.press(A), [Local(vec![key(A, KEY_DOWN)])]);
        r.km.local_device_replaced(Keyboard);
        // The new device never saw the press: its repeats and release are
        // dropped, and a fresh press goes through.
        assert!(r.frame(&[key(A, KEY_REPEAT)]).is_empty());
        assert!(r.release(A).is_empty());
        assert_eq!(r.press(A), [Local(vec![key(A, KEY_DOWN)])]);
    }

    #[test]
    fn oversized_capabilities_are_rejected() {
        let mut huge = Capabilities::new();
        for code in 0..0x40 {
            huge.insert_abs(code, crate::AbsInfo::default()).unwrap();
        }
        let hotkey = niox_config::DEFAULT_HOTKEY;
        assert!(HostKm::new(hotkey, ['a'], keyboard_only(huge.clone())).is_err());
        let mut r = Rig::new(&['a']);
        let abs = DeviceClass::Absolute(0);
        assert!(
            r.km.set_capabilities(abs, huge, r.now, &mut vec![])
                .is_err()
        );
        assert!(!r.km.capabilities().contains_key(&abs));
    }

    #[test]
    fn unexpected_messages() {
        let mut r = Rig::new(&['a']);
        let frame = Message::Frame {
            class: Keyboard,
            seq: 0,
            events: vec![key(A, 1)],
        };
        assert_eq!(r.km.on_message('a', &frame), Err(UnexpectedMessage));
        assert_eq!(
            r.km.on_message('z', &ack(Keyboard, 1)),
            Err(UnexpectedMessage)
        );
        // A class the host never sent.
        let abs = DeviceClass::Absolute(0);
        assert_eq!(r.km.on_message('a', &ack(abs, 1)), Err(UnexpectedMessage));
    }

    #[test]
    fn host_and_client_end_to_end() {
        // Everything the host sends, through the wire, into a client.
        let mut r = Rig::new(&['a']);
        let mut client = crate::ClientKm::new();
        let mut out = vec![];
        r.km.peer_up('a', r.now, &mut out);
        let mut played = vec![];
        let mut deliver = |r: &mut Rig, out: Vec<HostOutput<char>>, played: &mut Vec<_>| {
            for o in out {
                let Send { message, .. } = o else { continue };
                let msg = Message::decode(&message.to_bytes().unwrap()).unwrap();
                let reply = client.on_message(msg).unwrap();
                played.extend(reply.play);
                if let Some(ack) = reply.reply {
                    r.km.on_message('a', &ack).unwrap();
                }
            }
        };
        deliver(&mut r, out, &mut played);
        let out = r.hotkey();
        deliver(&mut r, out, &mut played);
        for code in [SHIFT, A] {
            let out = r.press(code);
            deliver(&mut r, out, &mut played);
        }
        let out = r.hotkey();
        deliver(&mut r, out, &mut played);
        assert_eq!(
            played,
            [
                key(SHIFT, KEY_DOWN),
                key(A, KEY_DOWN),
                key(A, KEY_UP),
                key(SHIFT, KEY_UP)
            ]
        );
        assert!(client.host_down().is_empty(), "nothing left held");
    }

    #[test]
    fn up_without_down_leaves_the_cycle_until_acked() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.hotkey();
        assert_eq!(r.km.focus(), Client('a'));
        // A replacement session, reported up with no down in between.
        let mut out = vec![];
        r.km.peer_up('a', r.now, &mut out);
        assert_eq!(out.first(), Some(&Focus(Host)));
        assert_eq!(r.km.ready_clients().count(), 0);
        assert!(
            sent(&r.press(A)).is_empty(),
            "nothing reaches the new session"
        );
    }

    #[test]
    fn frames_keep_their_class() {
        let mut r = Rig::new(&['a']);
        let btn = key(BTN_LEFT, KEY_DOWN);
        let mv = InputEvent::new(EV_REL, 0, 3);
        assert_eq!(
            r.frame_in(Pointer, &[btn, mv]),
            [local(Pointer, vec![btn, mv])]
        );
        r.connect('a');
        // The click is released on the host's pointer as focus leaves.
        assert_eq!(
            r.hotkey(),
            [
                local(Pointer, vec![key(BTN_LEFT, KEY_UP)]),
                Focus(Client('a'))
            ]
        );
        let out = r.frame_in(Pointer, &[mv]);
        assert!(matches!(
            &out[..],
            [Send {
                message: Message::Frame { class: Pointer, .. },
                ..
            }]
        ));
    }

    #[test]
    fn switching_releases_on_every_class() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        r.hotkey();
        r.press(A);
        r.frame_in(Pointer, &[key(BTN_LEFT, KEY_DOWN)]);
        let out = r.hotkey();
        let frames: Vec<_> = out
            .iter()
            .filter_map(|o| match o {
                Send {
                    message: Message::Frame { class, events, .. },
                    ..
                } => Some((*class, events.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            frames,
            [
                (Keyboard, vec![key(A, KEY_UP)]),
                (Pointer, vec![key(BTN_LEFT, KEY_UP)])
            ]
        );
        assert_eq!(out.last(), Some(&Focus(Host)));
    }

    #[test]
    fn replayed_key1_goes_to_the_device_key1_is_on() {
        // Meta held on the keyboard, then a click: the held-back Meta is
        // replayed on the keyboard, not the pointer, so the keyboard's
        // Meta release finds it there.
        let mut r = Rig::new(&['a']);
        assert!(r.press(META).is_empty());
        let click = key(BTN_LEFT, KEY_DOWN);
        assert_eq!(
            r.frame_in(Pointer, &[click]),
            [
                local(Keyboard, vec![key(META, KEY_DOWN)]),
                local(Pointer, vec![click])
            ]
        );
        assert_eq!(r.release(META), [Local(vec![key(META, KEY_UP)])]);
    }

    #[test]
    fn new_classes_go_to_connected_clients_without_leaving_the_cycle() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        let mut touchpad = Capabilities::new();
        touchpad
            .insert_abs(0x35, crate::AbsInfo::default())
            .unwrap();
        let abs = DeviceClass::Absolute(0);
        let mut out = vec![];
        r.km.set_capabilities(abs, touchpad.clone(), r.now, &mut out)
            .unwrap();
        assert_eq!(
            out,
            [Send {
                peer: 'a',
                message: Message::Capabilities {
                    class: abs,
                    generation: 1,
                    caps: touchpad
                }
            }]
        );
        // 'a' stays ready while the new class is pending.
        assert_eq!(r.km.ready_clients().collect::<Vec<_>>(), ['a']);
        r.km.on_message('a', &ack(abs, 1)).unwrap();
        assert_eq!(r.km.next_deadline(), None);

        // A client connecting now needs all three.
        let mut out = vec![];
        r.km.peer_up('b', r.now, &mut out);
        assert_eq!(out.len(), 3);
        r.km.on_message('b', &ack(Keyboard, 1)).unwrap();
        r.km.on_message('b', &ack(Pointer, 1)).unwrap();
        assert_eq!(r.km.ready_clients().collect::<Vec<_>>(), ['a']);
        r.km.on_message('b', &ack(abs, 1)).unwrap();
        assert_eq!(r.km.ready_clients().collect::<Vec<_>>(), ['a', 'b']);
    }

    const ABS_Y: u16 = 0x01;
    const MT_Y: u16 = 0x36;
    const BTN_TOUCH: u16 = 0x14a;
    const TOUCHPAD: DeviceClass = DeviceClass::Absolute(0);

    fn abs(code: u16, value: i32) -> InputEvent {
        InputEvent::new(crate::event::EV_ABS, code, value)
    }

    /// A one-slot touchpad (ABS_Y, its slot's Y, and BTN_TOUCH), with 'a'
    /// connected and acked.
    fn touchpad_rig() -> Rig {
        let range = crate::AbsInfo {
            maximum: 1000,
            ..crate::AbsInfo::default()
        };
        let mut c = Capabilities::new();
        c.insert(EV_KEY, BTN_TOUCH).unwrap();
        c.insert_abs(ABS_Y, range).unwrap();
        c.insert_abs(MT_Y, range).unwrap();
        c.insert_abs(crate::ABS_MT_TRACKING_ID, range).unwrap();
        c.insert_abs(crate::ABS_MT_SLOT, crate::AbsInfo::default())
            .unwrap();
        let hotkey = Hotkey {
            key1: META,
            key2: Some(GRAVE),
        };
        let mut classes = keyboard_only(caps());
        classes.insert(TOUCHPAD, c);
        let mut r = Rig {
            km: HostKm::new(hotkey, ['a'], classes).unwrap(),
            now: Instant::now(),
        };
        let mut out = vec![];
        r.km.peer_up('a', r.now, &mut out);
        r.ack_all(&out);
        r
    }

    fn touch(id: i32, y: Option<i32>) -> Vec<InputEvent> {
        let mut f = vec![abs(crate::ABS_MT_TRACKING_ID, id)];
        if let Some(y) = y {
            f.extend([abs(MT_Y, y), abs(ABS_Y, y)]);
        }
        f.push(key(BTN_TOUCH, if id == -1 { KEY_UP } else { KEY_DOWN }));
        f
    }

    /// What the device ends up with after a sync of slot Y `y`.
    fn sync_to(y: i32) -> Vec<InputEvent> {
        vec![
            abs(ABS_Y, y),
            abs(crate::ABS_MT_SLOT, 0),
            abs(MT_Y, y),
            abs(crate::ABS_MT_TRACKING_ID, -1),
            abs(crate::ABS_MT_SLOT, 0),
        ]
    }

    #[test]
    fn a_target_gaining_focus_gets_absolute_values_first() {
        let mut r = touchpad_rig();
        // The host's device starts with what the kernel reports.
        r.km.set_absolute_state(TOUCHPAD, &[abs(ABS_Y, 300), abs(MT_Y, 300)]);
        assert_eq!(
            r.frame_in(TOUCHPAD, &touch(1, Some(400))),
            [
                local(TOUCHPAD, sync_to(300)),
                local(TOUCHPAD, touch(1, Some(400)))
            ]
        );
        assert_eq!(
            r.frame_in(TOUCHPAD, &touch(-1, None)),
            [local(TOUCHPAD, touch(-1, None))],
            "only once"
        );

        // A touch at the same Y has none: the client gets it first.
        r.hotkey();
        assert_eq!(
            sent(&r.frame_in(TOUCHPAD, &touch(2, None))),
            [('a', sync_to(400)), ('a', touch(2, None))]
        );
        // A keyboard has nothing to sync.
        assert_eq!(sent(&r.press(A)), [('a', vec![key(A, KEY_DOWN)])]);
    }

    #[test]
    fn a_touch_in_progress_ends_when_focus_leaves() {
        let mut r = touchpad_rig();
        r.hotkey();
        r.frame_in(TOUCHPAD, &touch(5, Some(100)));
        let out = r.hotkey();
        assert_eq!(
            sent(&out),
            [(
                'a',
                vec![
                    key(BTN_TOUCH, KEY_UP),
                    abs(crate::ABS_MT_SLOT, 0),
                    abs(crate::ABS_MT_TRACKING_ID, -1),
                    abs(crate::ABS_MT_SLOT, 0),
                ]
            )]
        );
        // The host starts with no touch, and the touch's end doesn't
        // reach it.
        assert_eq!(
            r.frame_in(TOUCHPAD, &touch(-1, None)),
            [
                local(TOUCHPAD, sync_to(100)),
                local(TOUCHPAD, vec![abs(crate::ABS_MT_TRACKING_ID, -1)])
            ]
        );
    }

    #[test]
    fn a_recreated_device_is_brought_up_to_date() {
        let mut r = touchpad_rig();
        r.hotkey();
        r.frame_in(TOUCHPAD, &touch(1, Some(100)));
        r.frame_in(TOUCHPAD, &touch(-1, None));
        // The client acks new capabilities: its device may be new.
        r.km.on_message('a', &ack(TOUCHPAD, 1)).unwrap();
        assert_eq!(
            sent(&r.frame_in(TOUCHPAD, &touch(2, None))),
            [('a', sync_to(100)), ('a', touch(2, None))]
        );
        // So is a newly grabbed device's.
        r.km.set_absolute_state(TOUCHPAD, &[abs(ABS_Y, 7)]);
        let out = sent(&r.frame_in(TOUCHPAD, &touch(-1, None)));
        assert_eq!(out[0].1[0], abs(ABS_Y, 7));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn clients_are_told_as_focus_moves_to_and_from_them() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        r.connect('b');
        let switch = |r: &mut Rig| {
            let mut out = vec![];
            for (code, value) in [(META, 1), (GRAVE, 1), (GRAVE, 0), (META, 0)] {
                r.km.process_frame(Keyboard, &[key(code, value)], r.now, &mut out);
            }
            focus_messages(&out)
        };
        assert_eq!(switch(&mut r), [('a', true)]);
        assert_eq!(switch(&mut r), [('a', false), ('b', true)]);
        assert_eq!(switch(&mut r), [('b', false)]);
    }

    #[test]
    fn focus_messages_resend_with_backoff_until_acked() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        let t0 = r.now;
        assert_eq!(r.km.next_deadline(), None);
        let mut out = vec![];
        r.km.set_focus(Client('a'), t0, &mut out).unwrap();
        assert_eq!(r.km.next_deadline(), Some(t0 + CAPS_RESEND_INITIAL));

        let resend = |r: &mut Rig, at: Instant| {
            let mut out = vec![];
            r.km.poll(at, &mut out);
            out
        };
        let focus_1 = Send {
            peer: 'a',
            message: Message::Focus {
                generation: 1,
                focused: true,
            },
        };
        assert!(resend(&mut r, t0 + CAPS_RESEND_INITIAL / 2).is_empty());
        let t1 = t0 + CAPS_RESEND_INITIAL;
        assert_eq!(resend(&mut r, t1), std::slice::from_ref(&focus_1));
        assert_eq!(r.km.next_deadline(), Some(t1 + CAPS_RESEND_INITIAL * 2));

        // Focus moves on before the ack: only the newest is resent, and
        // an ack for the older one doesn't stop it.
        let mut out = vec![];
        r.km.set_focus(Host, t1, &mut out).unwrap();
        assert_eq!(focus_messages(&out), [('a', false)]);
        r.km.on_message('a', &Message::FocusAck { generation: 1 })
            .unwrap();
        let t2 = t1 + CAPS_RESEND_INITIAL;
        assert_eq!(focus_messages(&resend(&mut r, t2)), [('a', false)]);
        r.km.on_message('a', &Message::FocusAck { generation: 2 })
            .unwrap();
        assert_eq!(r.km.next_deadline(), None);
        assert!(resend(&mut r, t2 + CAPS_RESEND_MAX).is_empty());
    }

    #[test]
    fn a_dropped_session_isnt_told_and_stops_resends() {
        let mut r = Rig::new(&['a']);
        r.connect('a');
        let mut out = vec![];
        r.km.set_focus(Client('a'), r.now, &mut out).unwrap();
        let mut out = vec![];
        r.km.peer_down('a', r.now, &mut out);
        assert_eq!(out, [Focus(Host)]);
        assert_eq!(r.km.next_deadline(), None);

        // Nor is a replacement session that takes focus away.
        r.connect('a');
        r.km.set_focus(Client('a'), r.now, &mut vec![]).unwrap();
        let mut out = vec![];
        r.km.peer_up('a', r.now, &mut out);
        assert!(out.contains(&Focus(Host)));
        assert!(focus_messages(&out).is_empty());
    }

    #[test]
    fn focus_acks_from_strangers_are_unexpected() {
        let mut r = Rig::new(&['a']);
        assert!(
            r.km.on_message('z', &Message::FocusAck { generation: 1 })
                .is_err()
        );
        // From a client with nothing pending, harmless.
        assert!(
            r.km.on_message('a', &Message::FocusAck { generation: 1 })
                .is_ok()
        );
    }

    #[test]
    fn skipped_client_is_omitted_by_hotkey_but_reaches_explicit_focus() {
        let mut r = Rig::new(&['a', 'b']);
        r.connect('a');
        r.connect('b');
        r.km.set_skipped('a', true);
        assert!(r.km.is_skipped('a'));
        assert!(!r.km.in_focus_cycle('a'));
        assert!(r.km.in_focus_cycle('b'));
        assert_eq!(r.km.ready_clients().collect::<Vec<_>>(), ['a', 'b']);

        // Hotkey skips 'a' and goes straight to 'b', then back to host.
        r.hotkey();
        assert_eq!(r.km.focus(), Client('b'));
        r.hotkey();
        assert_eq!(r.km.focus(), Host);

        // Explicit focus still reaches 'a' and notifies it.
        let mut out = vec![];
        r.km.set_focus(Client('a'), r.now, &mut out).unwrap();
        assert_eq!(r.km.focus(), Client('a'));
        assert_eq!(focus_messages(&out), [('a', true)]);

        // Hotkey from 'a' moves to 'b' and skips 'a' on the next lap.
        r.hotkey();
        assert_eq!(r.km.focus(), Client('b'));
        r.hotkey();
        assert_eq!(r.km.focus(), Host);
        r.hotkey();
        assert_eq!(r.km.focus(), Client('b'));
    }
}
