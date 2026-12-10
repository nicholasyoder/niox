//! niox-session's audio: the [`Engine`] running in the user's PipeWire,
//! planned from the [`View`] and connected to the network by nioxd's
//! audio channel.
//!
//! While this niox-session holds the channel, niox is on, and audio
//! is enabled, a machine sends its audio to each connected host
//! (through the niox sink) and plays whatever its clients send.
//! Without the channel (not
//! granted, revoked for another user, or nioxd gone) the plan is empty:
//! the sink goes away and the default output goes back to a real one, so
//! the machine's audio is never sent nowhere.
//!
//! A host's clients can also be muted by hand (from the tray), which
//! lasts until niox-session stops: it's runtime state, not config.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use niox_audio::{Engine, Plan};
use niox_ipc::audio::MAX_PACKET;
use niox_ipc::{AudioChannel, AudioMode, Role, Target};
use tracing::{debug, info, warn};

use crate::view::View;

/// Minimum interval between repeated IPC audio drop warnings.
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

    fn reset(&mut self) -> u64 {
        let total = self.total;
        *self = Self::default();
        total
    }
}

/// The channel while it's held, shared with the engine's sends.
type Slot = Arc<Mutex<Option<Arc<AudioChannel>>>>;

#[derive(Debug)]
pub struct Audio {
    engine: Option<Arc<Engine>>,
    channel: Slot,
    outgoing_drops: Arc<Mutex<RateLimit>>,
    planned: Mutex<Planned>,
}

/// What the plan is made from, besides the channel.
#[derive(Debug, Default)]
struct Planned {
    view: View,
    /// Clients muted by hand, by name.
    muted: BTreeSet<String>,
}

impl Audio {
    /// Starts the engine. If it can't start, niox-session carries on
    /// without audio.
    pub fn start() -> Self {
        let channel: Slot = Arc::default();
        let outgoing_drops = Arc::new(Mutex::new(RateLimit::default()));
        let out = {
            let channel = Arc::clone(&channel);
            let outgoing_drops = Arc::clone(&outgoing_drops);
            let drop_one = move |peer: &str, why: &dyn std::fmt::Display| {
                if let Some(report) = lock(&outgoing_drops).record(Instant::now()) {
                    if report.suppressed > 0 {
                        warn!(
                            peer,
                            dropped = report.total,
                            suppressed = report.suppressed,
                            "dropped outgoing IPC audio to nioxd (peer={peer}, dropped={}, suppressed={}): {why}",
                            report.total,
                            report.suppressed,
                        );
                    } else {
                        warn!(
                            peer,
                            dropped = report.total,
                            "dropped outgoing IPC audio to nioxd (peer={peer}, dropped={}): {why}",
                            report.total,
                        );
                    }
                } else {
                    debug!(peer, "dropped outgoing IPC audio to nioxd: {why}");
                }
            };
            Arc::new(move |peer: &str, body: &[u8]| {
                let held = lock(&channel).clone();
                let Some(held) = held else {
                    return;
                };
                // Never waits: nioxd reads the channel on a thread of its
                // own, so it's full only if nioxd is stuck, and then the
                // audio is worthless anyway.
                match held.try_send(peer, body) {
                    Ok(true) => {}
                    Ok(false) => drop_one(peer, &"nioxd isn't keeping up"),
                    Err(e) => drop_one(peer, &e),
                }
            })
        };
        let engine = match Engine::start(out) {
            Ok(engine) => Some(Arc::new(engine)),
            Err(e) => {
                warn!(
                    "{:#}; running without audio",
                    anyhow::Error::from(e).context("starting audio")
                );
                None
            }
        };
        Self {
            engine,
            channel,
            outgoing_drops,
            planned: Mutex::default(),
        }
    }

    /// No engine: tests, which have no PipeWire.
    #[cfg(test)]
    pub fn none() -> Self {
        Self {
            engine: None,
            channel: Arc::default(),
            outgoing_drops: Arc::default(),
            planned: Mutex::default(),
        }
    }

    pub fn engine(&self) -> Option<Arc<Engine>> {
        self.engine.clone()
    }

    /// Takes the audio channel nioxd granted, or with `None` lets go of
    /// the one held, and replans.
    pub fn set_channel(&self, channel: Option<AudioChannel>, view: &View) {
        let channel = channel.map(Arc::new);
        let old = std::mem::replace(&mut *lock(&self.channel), channel.clone());
        let had_old = old.is_some();
        if let Some(old) = old {
            // Ends its reader.
            old.shutdown();
        }
        let dropped = lock(&self.outgoing_drops).reset();
        if had_old && dropped > 0 {
            warn!(dropped, "audio channel ended with outgoing IPC audio drops");
        }
        if let (Some(channel), Some(engine)) = (channel, &self.engine) {
            let engine = Arc::clone(engine);
            let spawned = thread::Builder::new()
                .name("audio-channel".into())
                .spawn(move || read(&channel, &engine));
            if let Err(e) = spawned {
                warn!("starting the audio channel's reader: {e}");
            }
        }
        self.update(view);
    }

    /// Brings the streams in line with `view` (and whether the channel is
    /// held).
    pub fn update(&self, view: &View) {
        let mut planned = lock(&self.planned);
        planned.view.clone_from(view);
        self.replan(&planned);
    }

    /// Mutes or unmutes the client named `peer`, by hand.
    pub fn set_muted(&self, peer: &str, muted: bool) {
        let mut planned = lock(&self.planned);
        let changed = if muted {
            planned.muted.insert(peer.to_owned())
        } else {
            planned.muted.remove(peer)
        };
        if changed {
            info!(peer, "{}", if muted { "muted" } else { "unmuted" });
            self.replan(&planned);
        }
    }

    /// The clients muted by hand.
    pub fn muted(&self) -> BTreeSet<String> {
        lock(&self.planned).muted.clone()
    }

    fn replan(&self, planned: &Planned) {
        let granted = lock(&self.channel).is_some();
        let plan = plan(&planned.view, granted, &planned.muted);
        if let Some(engine) = &self.engine {
            engine.set_plan(plan);
        }
    }
}

/// What to run, given what nioxd says, whether this niox-session holds
/// the audio channel, and the clients muted by hand.
pub fn plan(view: &View, granted: bool, muted: &BTreeSet<String>) -> Plan {
    let latency = Duration::from_millis(view.audio.latency_ms);
    if !granted || !view.enabled || !view.audio.enabled {
        return Plan {
            latency,
            ..Plan::default()
        };
    }
    let named = |role: Role, connected_only: bool| {
        view.peers
            .iter()
            .filter(|p| p.role == role && (p.connected || !connected_only))
            .map(|p| p.name.clone())
            .collect()
    };
    let receive_from: Vec<String> = named(Role::Client, false);
    let unfocused = |name: &str| match view.audio.mode {
        AudioMode::AlwaysMix => false,
        // Only the focused client is heard; with focus on the host, none.
        AudioMode::FollowFocus => !matches!(&view.focus, Some(Target::Client(f)) if f == name),
    };
    let muted = receive_from
        .iter()
        .filter(|name| muted.contains(*name) || unfocused(name))
        .cloned()
        .collect();
    Plan {
        // Only hosts that are there: with none, the machine's audio stays
        // on its own outputs.
        send_to: named(Role::Host, true),
        receive_from,
        muted,
        latency,
    }
}

/// Hands every packet on `channel` to the engine until the channel ends.
fn read(channel: &AudioChannel, engine: &Engine) {
    let mut buf = [0u8; MAX_PACKET];
    let mut bad = RateLimit::default();
    loop {
        match channel.recv(&mut buf) {
            Ok(Some(packet)) => engine.deliver(packet.peer, packet.body),
            Ok(None) => break,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                if let Some(report) = bad.record(Instant::now()) {
                    if report.suppressed > 0 {
                        warn!(
                            dropped = report.total,
                            suppressed = report.suppressed,
                            "dropped malformed packet on the audio channel: {e}"
                        );
                    } else {
                        warn!(
                            dropped = report.total,
                            "dropped malformed packet on the audio channel: {e}"
                        );
                    }
                } else {
                    debug!("bad packet on the audio channel: {e}");
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                warn!("reading the audio channel: {e}");
                break;
            }
        }
    }
    info!("audio channel closed");
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use niox_ipc::AudioSettings;

    use super::*;
    use crate::view::Peer;

    fn view(audio_enabled: bool) -> View {
        let peer = Peer::new;
        View {
            enabled: true,
            focus: None,
            peers: vec![
                peer("desk", Role::Client, true),
                peer("laptop", Role::Client, false),
                peer("office", Role::Host, true),
                peer("away", Role::Host, false),
            ],
            audio: AudioSettings {
                enabled: audio_enabled,
                latency_ms: 150,
                ..AudioSettings::default()
            },
        }
    }

    #[test]
    fn sends_to_connected_hosts_and_hears_every_client() {
        assert_eq!(
            plan(&view(true), true, &BTreeSet::new()),
            Plan {
                send_to: vec!["office".into()],
                receive_from: vec!["desk".into(), "laptop".into()],
                muted: vec![],
                latency: Duration::from_millis(150),
            }
        );
    }

    #[test]
    fn follow_focus_mutes_every_client_but_the_focused_one() {
        let mut view = view(true);
        view.audio.mode = AudioMode::FollowFocus;
        let muted = |focus: Option<Target>| {
            let view = View {
                focus,
                ..view.clone()
            };
            plan(&view, true, &BTreeSet::new()).muted
        };
        assert_eq!(
            muted(Some(Target::Client("desk".into()))),
            vec!["laptop".to_owned()]
        );
        assert_eq!(
            muted(Some(Target::Client("laptop".into()))),
            vec!["desk".to_owned()]
        );
        assert_eq!(
            muted(Some(Target::Host)),
            vec!["desk".to_owned(), "laptop".to_owned()]
        );
        // Focus on a peer that isn't a client (a stale event) mutes all.
        assert_eq!(muted(Some(Target::Client("office".into()))).len(), 2);
        // Every client is heard in always-mix, wherever focus is.
        view.audio.mode = AudioMode::AlwaysMix;
        view.focus = Some(Target::Host);
        assert!(plan(&view, true, &BTreeSet::new()).muted.is_empty());
    }

    #[test]
    fn clients_muted_by_hand_stay_muted_in_either_mode() {
        let mut view = view(true);
        let muted = BTreeSet::from(["laptop".to_owned(), "gone".to_owned()]);
        // Only configured clients, in config order.
        assert_eq!(plan(&view, true, &muted).muted, ["laptop"]);
        view.audio.mode = AudioMode::FollowFocus;
        view.focus = Some(Target::Client("laptop".into()));
        assert_eq!(plan(&view, true, &muted).muted, ["desk", "laptop"]);
    }

    #[test]
    fn nothing_without_the_channel_or_when_disabled() {
        let empty = Plan {
            latency: Duration::from_millis(150),
            ..Plan::default()
        };
        assert_eq!(plan(&view(true), false, &BTreeSet::new()), empty);
        assert_eq!(plan(&view(false), true, &BTreeSet::new()), empty);
        // niox itself off: no sink, no players, whatever audio says.
        let mut off = view(true);
        off.enabled = false;
        assert_eq!(plan(&off, true, &BTreeSet::new()), empty);
    }

    #[test]
    fn rate_limit_throttles_and_resets() {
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
        assert_eq!(
            limit.record(t0 + WARN_INTERVAL),
            Some(DropReport {
                total: 3,
                suppressed: 1
            })
        );
        assert_eq!(limit.reset(), 3);
        assert_eq!(
            limit.record(t0 + WARN_INTERVAL),
            Some(DropReport {
                total: 1,
                suppressed: 0
            })
        );
    }
}
