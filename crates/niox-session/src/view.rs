//! What niox-session knows about nioxd: focus and the configured peers,
//! built from the control socket's status and kept current by its events.
//!
//! This is the config slice niox-session gets from nioxd. It never reads
//! `/etc/niox/niox.toml` itself (it can't: the file is root-only).

use std::fmt;

use niox_ipc::{AudioSettings, Event, PeerStatus, Role, Status, Target};

/// nioxd's state, as far as niox-session cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// Whether this machine takes part at all (`[niox] enabled`). While
    /// off there are no sessions and no audio, whatever else says.
    pub enabled: bool,
    /// Where keyboard/mouse focus is; `None` when this machine hosts no
    /// clients.
    pub focus: Option<Target>,
    /// Every configured peer, in config order.
    pub peers: Vec<Peer>,
    /// The config's `[audio]` table.
    pub audio: AudioSettings,
}

impl Default for View {
    /// Nothing heard from nioxd yet. On, so the first snapshot from an
    /// on nioxd reports no spurious turn-on; while disconnected the
    /// tray shows nioxd as unreachable instead of this view.
    fn default() -> Self {
        Self {
            enabled: true,
            focus: None,
            peers: Vec::new(),
            audio: AudioSettings::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub name: String,
    /// The peer's role relative to this machine.
    pub role: Role,
    /// An encrypted session with the peer is up.
    pub connected: bool,
    /// For a client: connected and ready to take focus (including when
    /// skipped in the hotkey's cycle).
    pub ready: bool,
    /// For a client: connected, ready, and in the hotkey's focus cycle.
    pub in_focus_cycle: bool,
    /// For a client: kept out of the hotkey's focus cycle.
    pub skip: bool,
    /// For a host: its focus is on this machine.
    pub focused: bool,
}

/// One difference between two views, for logging and (later) for the
/// audio side to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Focus(Option<Target>),
    Added(Peer),
    Removed(String),
    Role {
        name: String,
        role: Role,
    },
    Connected(String),
    Disconnected(String),
    /// A client's focus-cycle skip flag changed.
    Skipped {
        name: String,
        skipped: bool,
    },
    /// This niox-session got (`true`) or lost the audio channel.
    Audio(bool),
    /// The audio settings changed (a reload).
    AudioSettings(AudioSettings),
    /// niox itself was turned on or off.
    Enabled(bool),
}

impl View {
    pub fn from_status(status: &Status) -> Self {
        Self {
            enabled: status.enabled,
            focus: status.focus.clone(),
            peers: status.peers.iter().map(Peer::from_status).collect(),
            audio: status.audio,
        }
    }

    /// Applies an event from nioxd and returns what changed.
    pub fn apply(&mut self, event: &Event) -> Vec<Change> {
        let mut new = self.clone();
        match event {
            Event::Focus { focus } => new.focus = Some(focus.clone()),
            Event::Peer(status) => {
                if let Some(peer) = new.peers.iter_mut().find(|p| p.name == status.name) {
                    *peer = Peer::from_status(status);
                }
            }
            Event::Status(status) => new = Self::from_status(status),
            // About this connection, not nioxd's state.
            Event::Audio { .. } => {}
        }
        self.replace(new)
    }

    /// Replaces this view with `new` (e.g. the snapshot after
    /// reconnecting) and returns what changed.
    pub fn replace(&mut self, new: Self) -> Vec<Change> {
        let changes = diff(self, &new);
        *self = new;
        changes
    }
}

impl Peer {
    fn from_status(status: &PeerStatus) -> Self {
        Self {
            name: status.name.clone(),
            role: status.role,
            connected: status.connected,
            ready: status.is_ready(),
            in_focus_cycle: status.in_focus_cycle,
            skip: status.skip,
            focused: status.focused,
        }
    }
}

#[cfg(test)]
impl Peer {
    /// A peer as nioxd would report it: a connected client is ready and in
    /// the focus cycle, and no host has focus here.
    pub fn new(name: &str, role: Role, connected: bool) -> Self {
        let ready = connected && role == Role::Client;
        Self {
            name: name.into(),
            role,
            connected,
            ready,
            in_focus_cycle: ready,
            skip: false,
            focused: false,
        }
    }
}

/// Peers are matched by name: the view has nothing else to match on, and
/// a renamed peer is fine to treat as one removed and one added.
fn diff(old: &View, new: &View) -> Vec<Change> {
    let mut changes = Vec::new();
    if old.enabled != new.enabled {
        changes.push(Change::Enabled(new.enabled));
    }
    if old.focus != new.focus {
        changes.push(Change::Focus(new.focus.clone()));
    }
    if old.audio != new.audio {
        changes.push(Change::AudioSettings(new.audio));
    }
    for peer in &old.peers {
        if !new.peers.iter().any(|p| p.name == peer.name) {
            changes.push(Change::Removed(peer.name.clone()));
        }
    }
    for peer in &new.peers {
        let Some(was) = old.peers.iter().find(|p| p.name == peer.name) else {
            changes.push(Change::Added(peer.clone()));
            continue;
        };
        if was.role != peer.role {
            changes.push(Change::Role {
                name: peer.name.clone(),
                role: peer.role,
            });
        }
        match (was.connected, peer.connected) {
            (false, true) => changes.push(Change::Connected(peer.name.clone())),
            (true, false) => changes.push(Change::Disconnected(peer.name.clone())),
            _ => {}
        }
        if was.skip != peer.skip {
            changes.push(Change::Skipped {
                name: peer.name.clone(),
                skipped: peer.skip,
            });
        }
    }
    changes
}

impl fmt::Display for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Change::Focus(None) => write!(f, "focus: none (this machine hosts no clients)"),
            Change::Focus(Some(Target::Host)) => write!(f, "focus: host (this machine)"),
            Change::Focus(Some(Target::Client(name))) => write!(f, "focus: {name}"),
            Change::Added(p) => write!(
                f,
                "peer {} ({}) added, {}",
                p.name,
                p.role.as_str(),
                if p.connected {
                    "connected"
                } else {
                    "disconnected"
                }
            ),
            Change::Removed(name) => write!(f, "peer {name} removed"),
            Change::Role { name, role } => write!(f, "peer {name} is now a {}", role.as_str()),
            Change::Connected(name) => write!(f, "peer {name} connected"),
            Change::Disconnected(name) => write!(f, "peer {name} disconnected"),
            Change::Skipped {
                name,
                skipped: true,
            } => write!(f, "peer {name} skipped in focus cycle"),
            Change::Skipped {
                name,
                skipped: false,
            } => write!(f, "peer {name} included in focus cycle"),
            Change::Audio(true) => write!(f, "audio channel granted"),
            Change::Audio(false) => write!(f, "audio channel revoked (another user is active)"),
            Change::AudioSettings(a) if a.enabled => write!(
                f,
                "audio settings: {}, latency {}ms",
                a.mode.as_str(),
                a.latency_ms
            ),
            Change::AudioSettings(_) => write!(f, "audio settings: disabled"),
            Change::Enabled(true) => write!(f, "niox turned on"),
            Change::Enabled(false) => write!(f, "niox turned off"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use niox_ipc::protocol::PROTOCOL_VERSION;

    fn peer(name: &str, role: Role, connected: bool) -> PeerStatus {
        let ready = connected && role == Role::Client;
        PeerStatus {
            name: name.into(),
            address: format!("{name}.lan"),
            role,
            connected,
            in_focus_cycle: ready,
            ready,
            skip: false,
            focused: false,
        }
    }

    fn status(focus: Option<Target>, peers: Vec<PeerStatus>) -> Status {
        Status {
            version: "0.1.0".into(),
            protocol: PROTOCOL_VERSION,
            public_key: "k".into(),
            port: 4777,
            enabled: true,
            focus,
            peers,
            audio: Default::default(),
        }
    }

    fn client(name: &str) -> Target {
        Target::Client(name.into())
    }

    #[test]
    fn from_status_keeps_what_the_session_needs() {
        let view = View::from_status(&status(
            Some(Target::Host),
            vec![peer("a", Role::Client, true), peer("b", Role::Host, false)],
        ));
        assert_eq!(view.focus, Some(Target::Host));
        assert_eq!(
            view.peers,
            vec![
                Peer::new("a", Role::Client, true),
                Peer::new("b", Role::Host, false),
            ]
        );
    }

    #[test]
    fn focus_events() {
        let mut view = View::from_status(&status(
            Some(Target::Host),
            vec![peer("a", Role::Client, true)],
        ));
        let event = Event::Focus { focus: client("a") };
        assert_eq!(view.apply(&event), vec![Change::Focus(Some(client("a")))]);
        assert_eq!(view.focus, Some(client("a")));
        // The same focus again changes nothing.
        assert!(view.apply(&event).is_empty());
    }

    #[test]
    fn peer_events() {
        let mut view = View::from_status(&status(
            Some(Target::Host),
            vec![peer("a", Role::Client, false)],
        ));
        let up = Event::Peer(peer("a", Role::Client, true));
        assert_eq!(view.apply(&up), vec![Change::Connected("a".into())]);
        // A change the session doesn't track (e.g. joining the focus
        // cycle) reports nothing.
        let mut not_ready = peer("a", Role::Client, true);
        not_ready.ready = false;
        not_ready.in_focus_cycle = false;
        assert!(view.apply(&Event::Peer(not_ready)).is_empty());
        let mut skipped = peer("a", Role::Client, true);
        skipped.skip = true;
        skipped.in_focus_cycle = false;
        assert_eq!(
            view.apply(&Event::Peer(skipped)),
            vec![Change::Skipped {
                name: "a".into(),
                skipped: true,
            }]
        );
        let down = Event::Peer(peer("a", Role::Client, false));
        assert_eq!(
            view.apply(&down),
            vec![
                Change::Disconnected("a".into()),
                Change::Skipped {
                    name: "a".into(),
                    skipped: false,
                },
            ]
        );
        // An event for a peer the view doesn't know is ignored.
        assert!(
            view.apply(&Event::Peer(peer("zz", Role::Host, true)))
                .is_empty()
        );
    }

    #[test]
    fn status_events_after_a_reload() {
        let mut view = View::from_status(&status(
            Some(client("a")),
            vec![peer("a", Role::Client, true), peer("b", Role::Client, true)],
        ));
        let reloaded = status(
            None,
            vec![peer("b", Role::Host, true), peer("c", Role::Host, false)],
        );
        assert_eq!(
            view.apply(&Event::Status(reloaded)),
            vec![
                Change::Focus(None),
                Change::Removed("a".into()),
                Change::Role {
                    name: "b".into(),
                    role: Role::Host
                },
                Change::Added(Peer::new("c", Role::Host, false)),
            ]
        );
    }

    #[test]
    fn audio_settings_changes() {
        let mut view = View::from_status(&status(None, vec![]));
        let mut reloaded = status(None, vec![]);
        reloaded.audio.latency_ms = 80;
        let changes = view.apply(&Event::Status(reloaded.clone()));
        assert_eq!(changes, vec![Change::AudioSettings(reloaded.audio)]);
        assert_eq!(
            changes[0].to_string(),
            "audio settings: always-mix, latency 80ms"
        );
        assert_eq!(view.audio.latency_ms, 80);
        reloaded.audio.enabled = false;
        assert_eq!(
            view.apply(&Event::Status(reloaded))[0].to_string(),
            "audio settings: disabled"
        );
    }

    #[test]
    fn turning_off_and_on() {
        let mut view = View::from_status(&status(
            Some(Target::Host),
            vec![peer("a", Role::Client, true)],
        ));
        let mut off = status(None, vec![peer("a", Role::Client, false)]);
        off.enabled = false;
        let changes = view.apply(&Event::Status(off));
        assert_eq!(
            changes,
            [
                Change::Enabled(false),
                Change::Focus(None),
                Change::Disconnected("a".into()),
            ]
        );
        assert_eq!(changes[0].to_string(), "niox turned off");
        assert!(!view.enabled);

        let mut on = status(Some(Target::Host), vec![peer("a", Role::Client, false)]);
        on.enabled = true;
        assert_eq!(view.apply(&Event::Status(on))[0], Change::Enabled(true));
        assert!(view.enabled);
    }

    #[test]
    fn reconnecting_reports_what_changed_while_away() {
        let mut view = View::from_status(&status(
            Some(client("a")),
            vec![peer("a", Role::Client, true)],
        ));
        // nioxd restarted: focus is home and the client hasn't
        // reconnected yet.
        let snapshot = View::from_status(&status(
            Some(Target::Host),
            vec![peer("a", Role::Client, false)],
        ));
        assert_eq!(
            view.replace(snapshot),
            vec![
                Change::Focus(Some(Target::Host)),
                Change::Disconnected("a".into())
            ]
        );
    }

    #[test]
    fn display() {
        assert_eq!(
            Change::Focus(Some(client("desk"))).to_string(),
            "focus: desk"
        );
        assert_eq!(
            Change::Focus(Some(Target::Host)).to_string(),
            "focus: host (this machine)"
        );
        assert_eq!(
            Change::Added(Peer::new("desk", Role::Client, false)).to_string(),
            "peer desk (client) added, disconnected"
        );
    }
}
