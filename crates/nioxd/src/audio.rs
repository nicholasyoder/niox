//! The audio relay: Roc packets between the niox-session holding the
//! audio channel and the transport, as `Subsystem::Audio`. See
//! ARCHITECTURE.md, "niox-session".
//!
//! nioxd does no audio work itself; it only moves bodies. Outbound
//! packets are read from the channel on a thread of their own and sealed
//! and sent to the peer they name. Inbound ones are written to the channel
//! from the transport's driver thread without waiting: if niox-session has
//! fallen behind they are dropped (Roc conceals the loss), so a stalled
//! niox-session never delays the driver thread, and with it KM.
//!
//! The control socket decides who holds the channel and hands nioxd its
//! end ([`Relay::set_channel`]). The relay follows the transport through
//! KM restarts ([`Relay::set_handle`]).

use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use niox_ipc::AudioChannel;
use niox_ipc::audio::MAX_PACKET;
use niox_transport::{Handle, PeerId, SendError, Subsystem};
use tracing::{debug, error, info, warn};

/// Minimum interval between repeated drop/error warnings for the same
/// condition.
const WARN_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DropReport {
    total: u64,
    suppressed: u64,
}

#[derive(Debug, Default)]
struct RateLimit {
    total: u64,
    suppressed: u64,
    last_warn: Option<Instant>,
}

impl RateLimit {
    fn record(&mut self, now: Instant) -> Option<DropReport> {
        self.total += 1;
        let due = self
            .last_warn
            .is_none_or(|last| now.saturating_duration_since(last) >= WARN_INTERVAL);
        if due {
            let suppressed = std::mem::take(&mut self.suppressed);
            self.last_warn = Some(now);
            Some(DropReport {
                total: self.total,
                suppressed,
            })
        } else {
            self.suppressed += 1;
            None
        }
    }

    fn total(&self) -> u64 {
        self.total
    }

    fn reset(&mut self) -> u64 {
        let total = self.total;
        *self = Self::default();
        total
    }
}

#[derive(Debug, Default)]
pub struct Relay {
    /// nioxd's end of the channel, while a niox-session holds it.
    channel: Mutex<Option<Arc<AudioChannel>>>,
    /// The thread reading it.
    reader: Mutex<Option<JoinHandle<()>>>,
    /// The running transport, if any.
    handle: Mutex<Option<Handle>>,
    /// Inbound bodies dropped because niox-session was behind.
    inbound_drops: Mutex<RateLimit>,
    /// Unexpected errors sending inbound bodies to niox-session.
    inbound_errors: Mutex<RateLimit>,
}

impl Relay {
    /// Uses `handle` (or nothing, while KM is down) for outbound packets.
    pub fn set_handle(&self, handle: Option<Handle>) {
        *lock(&self.handle) = handle;
    }

    /// Replaces nioxd's end of the audio channel, closing the old one
    /// (which ends that channel for whoever held it).
    pub fn set_channel(self: &Arc<Self>, channel: Option<AudioChannel>) {
        let channel = channel.map(Arc::new);
        let old = std::mem::replace(&mut *lock(&self.channel), channel.clone());
        let had_old = old.is_some();
        if let Some(old) = old {
            // Wakes the reader, which then finishes.
            old.shutdown();
        }
        let mut reader = lock(&self.reader);
        if let Some(t) = reader.take()
            && t.join().is_err()
        {
            error!("the audio channel's reader thread panicked");
        }
        let dropped = lock(&self.inbound_drops).reset();
        let errors = lock(&self.inbound_errors).reset();
        if had_old && (dropped > 0 || errors > 0) {
            warn!(
                dropped,
                errors,
                "audio channel ended with inbound IPC audio drops (dropped={dropped}, errors={errors})"
            );
        }
        let Some(channel) = channel else {
            return;
        };
        let relay = Arc::clone(self);
        match thread::Builder::new()
            .name("audio out".into())
            .spawn(move || relay.forward_outbound(&channel))
        {
            Ok(t) => *reader = Some(t),
            Err(e) => {
                error!("starting the audio channel's reader: {e}");
                if let Some(channel) = lock(&self.channel).take() {
                    channel.shutdown();
                }
            }
        }
    }

    /// Closes the channel, if open, and waits for its reader.
    pub fn shutdown(self: &Arc<Self>) {
        self.set_channel(None);
        self.set_handle(None);
    }

    /// Passes an audio body from `peer` to niox-session, on the transport's
    /// driver thread. Never waits.
    pub fn deliver(&self, handle: &Handle, peer: PeerId, body: &[u8]) {
        let Some(channel) = lock(&self.channel).clone() else {
            return;
        };
        let name = handle.peer_name(peer);
        self.deliver_on(&channel, &name, body);
    }

    fn deliver_on(&self, channel: &AudioChannel, peer: &str, body: &[u8]) {
        match channel.try_send(peer, body) {
            Ok(true) => {}
            Ok(false) => {
                if let Some(report) = lock(&self.inbound_drops).record(Instant::now()) {
                    if report.suppressed > 0 {
                        warn!(
                            peer,
                            dropped = report.total,
                            suppressed = report.suppressed,
                            "niox-session is behind on audio; dropping inbound IPC packets \
                             (peer={peer}, dropped={}, suppressed={})",
                            report.total,
                            report.suppressed,
                        );
                    } else {
                        warn!(
                            peer,
                            dropped = report.total,
                            "niox-session is behind on audio; dropping inbound IPC packets \
                             (peer={peer}, dropped={})",
                            report.total,
                        );
                    }
                } else {
                    debug!(
                        peer,
                        "niox-session is behind on audio; dropped inbound IPC packet"
                    );
                }
            }
            // niox-session closed its end; the control socket is about to
            // notice and close ours.
            Err(e) if is_closed(&e) => {}
            Err(e) => {
                if let Some(report) = lock(&self.inbound_errors).record(Instant::now()) {
                    if report.suppressed > 0 {
                        warn!(
                            peer,
                            count = report.total,
                            suppressed = report.suppressed,
                            "passing audio to niox-session: {e}"
                        );
                    } else {
                        warn!(
                            peer,
                            count = report.total,
                            "passing audio to niox-session: {e}"
                        );
                    }
                } else {
                    debug!(peer, "passing audio to niox-session: {e}");
                }
            }
        }
    }

    /// Sends what niox-session writes to the peers it names, until the
    /// channel ends.
    fn forward_outbound(&self, channel: &AudioChannel) {
        info!("audio channel open");
        let mut buf = [0u8; MAX_PACKET];
        let mut send_errors = RateLimit::default();
        let mut unknown_peer = RateLimit::default();
        loop {
            let packet = match channel.recv(&mut buf) {
                Ok(Some(packet)) => packet,
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    warn!("niox-session sent a malformed audio packet: {e}");
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if !is_closed(&e) {
                        warn!("reading the audio channel: {e}");
                    }
                    break;
                }
            };
            let handle = lock(&self.handle);
            let Some(handle) = handle.as_ref() else {
                continue;
            };
            let Some(peer) = handle.peer_id(packet.peer) else {
                if unknown_peer.record(Instant::now()).is_some() {
                    debug!(
                        peer = packet.peer,
                        count = unknown_peer.total(),
                        "audio for a peer that isn't configured"
                    );
                }
                continue;
            };
            match handle.send(peer, Subsystem::Audio, packet.body) {
                // A peer that's down: the stream carries on once it's back.
                Ok(()) | Err(SendError::NotConnected) => {}
                Err(e) => {
                    if let Some(report) = send_errors.record(Instant::now()) {
                        if report.suppressed > 0 {
                            warn!(
                                peer = packet.peer,
                                dropped = report.total,
                                suppressed = report.suppressed,
                                "sending outbound audio failed: {:#}",
                                anyhow::Error::from(e)
                            );
                        } else {
                            warn!(
                                peer = packet.peer,
                                dropped = report.total,
                                "sending outbound audio failed: {:#}",
                                anyhow::Error::from(e)
                            );
                        }
                    } else {
                        debug!(
                            peer = packet.peer,
                            "sending outbound audio failed: {:#}",
                            anyhow::Error::from(e)
                        );
                    }
                }
            }
        }
        if send_errors.total() > 0 {
            warn!(
                outbound_drops = send_errors.total(),
                "audio channel closed with outbound audio send failures"
            );
        } else {
            info!("audio channel closed");
        }
    }
}

fn is_closed(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::NotConnected
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_warns_immediately_then_throttles() {
        let mut limit = RateLimit::default();
        let t0 = Instant::now();
        assert_eq!(
            limit.record(t0),
            Some(DropReport {
                total: 1,
                suppressed: 0
            })
        );
        assert_eq!(limit.record(t0 + Duration::from_secs(1)), None);
        assert_eq!(limit.record(t0 + Duration::from_secs(4)), None);
        assert_eq!(
            limit.record(t0 + WARN_INTERVAL),
            Some(DropReport {
                total: 4,
                suppressed: 2
            })
        );
        assert_eq!(limit.reset(), 4);
        assert_eq!(limit.total(), 0);
    }

    #[test]
    fn relay_counts_inbound_channel_backpressure_drops() {
        let relay = Relay::default();
        let (a, _b) = AudioChannel::pair().unwrap();
        let body = [0u8; 900];
        let mut sent = 0;
        while lock(&relay.inbound_drops).total() == 0 {
            relay.deliver_on(&a, "client", &body);
            sent += 1;
            assert!(sent < 100_000, "audio channel never filled");
        }
        // Further writes keep counting drops.
        for _ in 0..5 {
            relay.deliver_on(&a, "client", &body);
        }
        assert_eq!(lock(&relay.inbound_drops).total(), 6);
    }
}
