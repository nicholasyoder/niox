//! The client loop: play what each host sends into its virtual devices,
//! through any [`Playback`] (uinput in nioxd, Quartz in niox-mac).
//! Everything here runs on the transport's driver thread.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;

use niox_transport::{Event, Handle, PeerId, SendError, Subsystem};
use tracing::{debug, error, info, warn};

use crate::class::DeviceClass;
use crate::client::ClientKm;
use crate::event::InputEvent;
use crate::playback::Playback;
use crate::wire::Message;

/// One host driving this machine.
#[derive(Debug, Default)]
struct FromHost<P> {
    km: ClientKm,
    /// A device per class, each created once the host sends that class's
    /// capabilities. Removing one, or dropping them all, releases
    /// anything held on it.
    playback: P,
}

/// Every peer whose role is `host`, each with its own [`Playback`].
#[derive(Debug)]
pub struct Hosts<P> {
    hosts: HashMap<PeerId, FromHost<P>>,
    buf: Vec<u8>,
}

impl<P> Default for Hosts<P> {
    fn default() -> Self {
        Self {
            hosts: HashMap::new(),
            buf: Vec::new(),
        }
    }
}

impl<P: Playback + Default> Hosts<P> {
    /// Sets which peers are hosts (e.g. after a config reload). Hosts kept
    /// carry on as they were; a new one waits for capabilities. A removed
    /// host's virtual device is destroyed, which releases anything it
    /// left held.
    pub fn set(&mut self, hosts: impl IntoIterator<Item = PeerId>) {
        let mut old = std::mem::take(&mut self.hosts);
        for peer in hosts {
            let host = old.remove(&peer).unwrap_or_default();
            self.hosts.insert(peer, host);
        }
        if !old.is_empty() {
            info!(
                hosts = old.len(),
                "hosts removed; their virtual devices are gone"
            );
        }
    }

    /// Whether `peer` is a host whose focus is on this machine.
    pub fn is_focused(&self, peer: PeerId) -> bool {
        self.hosts.get(&peer).is_some_and(|h| h.km.is_focused())
    }

    /// Handles a transport event for a peer whose role is `host`. Returns
    /// whether that host's focus moved to or away from this machine.
    pub fn on_event(&mut self, handle: &Handle, event: Event<'_>) -> bool {
        match event {
            // The host starts by sending capabilities.
            Event::Up(_) => false,
            Event::Down(peer) => {
                let Some(host) = self.host(peer) else {
                    return false;
                };
                let focused = host.km.is_focused();
                let releases = host.km.host_down();
                if !releases.is_empty() {
                    info!(
                        host = %handle.peer_name(peer),
                        keys = releases.iter().map(|(_, r)| r.len()).sum::<usize>(),
                        "host disconnected; releasing its held keys"
                    );
                }
                for (class, events) in releases {
                    play(host, class, &events, handle, peer);
                }
                focused
            }
            Event::Data { peer, body, .. } => match Message::decode(body) {
                Ok(message) => self.on_message(handle, peer, message),
                Err(e) => {
                    debug!(peer = %handle.peer_name(peer), "dropped a KM message: {e}");
                    false
                }
            },
        }
    }

    /// Returns whether the message moved the host's focus.
    fn on_message(&mut self, handle: &Handle, peer: PeerId, message: Message) -> bool {
        let Some(host) = self.host(peer) else {
            return false;
        };
        let Some(out) = host.km.on_message(message) else {
            debug!(
                peer = %handle.peer_name(peer),
                "unexpected KM message from a host"
            );
            return false;
        };
        if let Some(focused) = out.focused {
            info!(
                host = %handle.peer_name(peer),
                "{}",
                if focused {
                    "focus moved here"
                } else {
                    "focus moved away"
                }
            );
        }
        let class = out.class;
        if let Some(caps) = out.recreate {
            // A host with nothing in this class yet has nothing to play
            // into it; its next capabilities, once it has some, create the
            // device.
            // The old device, if any, goes away either way.
            let created = if caps.is_empty() {
                host.playback.remove(class);
                Ok(false)
            } else {
                host.playback.create(class, &caps).map(|()| true)
            };
            match created {
                Ok(true) => {
                    info!(host = %handle.peer_name(peer), %class, "virtual device created");
                }
                Ok(false) => {}
                Err(e) => {
                    error!(host = %handle.peer_name(peer), "{}", Chain(&e));
                    // Forget the class without acknowledging, so the
                    // host's resend retries creating the device.
                    host.km.forget(class);
                    return false;
                }
            }
        }
        play(host, class, &out.play, handle, peer);
        if let Some(reply) = out.reply {
            send(handle, &mut self.buf, peer, &reply);
        }
        out.focused.is_some()
    }

    fn host(&mut self, peer: PeerId) -> Option<&mut FromHost<P>> {
        self.hosts.get_mut(&peer)
    }
}

fn play<P: Playback>(
    host: &mut FromHost<P>,
    class: DeviceClass,
    events: &[InputEvent],
    handle: &Handle,
    peer: PeerId,
) {
    if events.is_empty() {
        return;
    }
    if let Err(e) = host.playback.play(class, events) {
        warn!(host = %handle.peer_name(peer), "{}", Chain(&e));
    }
}

/// Encodes and sends a KM message, reusing `buf`. Failures are logged at
/// debug level only: a peer that can't be reached is about to be declared
/// down, and per-frame warnings would flood the log until then.
pub fn send(handle: &Handle, buf: &mut Vec<u8>, peer: PeerId, message: &Message) {
    buf.clear();
    if let Err(e) = message.encode(buf) {
        error!(peer = %handle.peer_name(peer), "encoding a KM message: {e}");
        return;
    }
    match handle.send(peer, Subsystem::Km, buf) {
        Ok(()) | Err(SendError::NotConnected) => {}
        Err(e) => debug!(
            peer = %handle.peer_name(peer),
            "sending a KM message: {}",
            Chain(&e)
        ),
    }
}

/// An error and its sources, joined by `": "` (as anyhow's `{:#}`).
struct Chain<'a>(&'a dyn Error);

impl fmt::Display for Chain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(e) = source {
            write!(f, ": {e}")?;
            source = e.source();
        }
        Ok(())
    }
}
