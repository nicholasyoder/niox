//! The client side: play what each host sends into a virtual device.
//! Everything here runs on the transport's driver thread.

use std::collections::{BTreeMap, HashMap};

use niox_km::device::VirtualDevice;
use niox_km::{ClientKm, DeviceClass, InputEvent, Message};
use niox_transport::{Event, Handle, PeerId};
use tracing::{debug, error, info, warn};

use super::send;

/// One host driving this machine.
#[derive(Debug, Default)]
struct FromHost {
    km: ClientKm,
    /// One per device class, each created once the host sends that
    /// class's capabilities. Destroying one (on drop) releases anything
    /// held on it.
    devs: BTreeMap<DeviceClass, VirtualDevice>,
}

/// Every peer whose role is `host`.
#[derive(Debug, Default)]
pub struct Hosts {
    hosts: HashMap<PeerId, FromHost>,
    buf: Vec<u8>,
}

impl Hosts {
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
            let created = if caps.is_empty() {
                Ok(None)
            } else {
                VirtualDevice::create(class, &caps).map(Some)
            };
            // The old device, if any, goes away here.
            host.devs.remove(&class);
            match created {
                Ok(Some(dev)) => {
                    info!(host = %handle.peer_name(peer), %class, "virtual device created");
                    host.devs.insert(class, dev);
                }
                Ok(None) => {}
                Err(e) => {
                    error!(
                        host = %handle.peer_name(peer),
                        "{:#}",
                        anyhow::Error::from(e)
                    );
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

    fn host(&mut self, peer: PeerId) -> Option<&mut FromHost> {
        self.hosts.get_mut(&peer)
    }
}

fn play(
    host: &mut FromHost,
    class: DeviceClass,
    events: &[InputEvent],
    handle: &Handle,
    peer: PeerId,
) {
    if events.is_empty() {
        return;
    }
    if let Some(dev) = host.devs.get_mut(&class)
        && let Err(e) = dev.play(events)
    {
        warn!(
            host = %handle.peer_name(peer),
            "{:#}",
            anyhow::Error::from(e)
        );
    }
}
