//! The messages on the control socket. Each is one line of JSON.
//!
//! Requests carry a `cmd`:
//!
//! ```json
//! {"cmd":"status"}
//! {"cmd":"focus","target":"host"}
//! {"cmd":"focus","target":{"client":"desk"}}
//! {"cmd":"subscribe"}
//! {"cmd":"reload"}
//! {"cmd":"audio"}
//! {"cmd":"config"}
//! {"cmd":"edit","revision":"…","edits":[{"op":"set","field":"audio.mode","value":"follow-focus"}]}
//! {"cmd":"capture_hotkey","timeout_ms":10000}
//! ```
//!
//! An `edit` carries a list of changes, applied all or none:
//!
//! ```json
//! {"op":"add_peer","peer":{"name":"desk","address":"192.168.1.20","public_key":"…","role":"client"}}
//! {"op":"set_peer","name":"desk","changes":{"address":"desk.lan"}}
//! {"op":"remove_peer","name":"desk"}
//! {"op":"set","field":"km.hotkey","value":[125,41]}
//! {"op":"set","field":"audio.latency_ms","value":null}
//! ```
//!
//! A `set` with a `null` value removes the field, so its default applies.
//!
//! Everything nioxd sends carries a `type`. `status` answers `status` and
//! `subscribe` (as the starting snapshot), `reloaded` answers a successful
//! `reload`, `config` answers `config`, `edited` a successful `edit`,
//! `hotkey` a successful `capture_hotkey`, `ok`
//! and `error` answer the rest, and `event` lines follow a `subscribe`
//! (`audio` events follow an `audio` request instead):
//!
//! ```json
//! {"type":"status","version":"0.1.0","protocol":1,"public_key":"…","port":4777,"enabled":true,
//!  "focus":"host","peers":[{"name":"desk","address":"192.168.1.20","role":"client",
//!  "connected":true,"in_focus_cycle":true,"ready":true,"skip":false,"focused":false}],
//!  "audio":{"enabled":true,"mode":"always-mix","latency_ms":200}}
//! {"type":"ok"}
//! {"type":"reloaded","changes":["hotkey changed","peer \"desk\" added"]}
//! {"type":"config","revision":"…","port":4777,"hotkey":[125,41],"enabled":true,
//!  "audio":{"enabled":true,"mode":"always-mix","latency_ms":200},
//!  "peers":[{"name":"desk","address":"192.168.1.20","public_key":"…","role":"client"}]}
//! {"type":"edited","revision":"…","changes":["peer \"desk\" added"]}
//! {"type":"hotkey","keys":[125,41]}
//! {"type":"error","message":"no client named \"desk\""}
//! {"type":"error","message":"audio.latency_ms: 5 is out of range (10..=2000)","field":"audio.latency_ms"}
//! {"type":"event","event":"focus","focus":{"client":"desk"}}
//! {"type":"event","event":"peer","name":"desk",…,"connected":false,"in_focus_cycle":false,"ready":false,"skip":false,"focused":false}
//! {"type":"event","event":"audio","granted":true}
//! ```
//!
//! A `config` reply is the config file's editable part (everything but
//! the private key), and its `revision` names that version of the file.
//! An `edit` names the revision it was made against, and is refused if
//! the file has changed since (`"stale":true` on the error); otherwise
//! nioxd edits the file as written, validates it, writes it, and reloads,
//! and `edited` has the new revision and what the reload changed. An
//! error about one field names it in `field`, as the config's errors do
//! (`audio.mode`, `peer[1] ("desk").address`).
//!
//! A `capture_hotkey` reply comes once the next key combination pressed
//! on the host's keyboards is released: its evdev key codes in press
//! order, ready for a `km.hotkey` edit (which refuses more than two).
//! Until then those keys reach no target, and the current hotkey doesn't
//! switch focus. It's an error after `timeout_ms` (default
//! [`CAPTURE_TIMEOUT_DEFAULT_MS`], at most [`CAPTURE_TIMEOUT_MAX_MS`]),
//! on a machine that hosts no clients, and the capture is cancelled if
//! the connection closes first.
//!
//! An `audio` event with `granted: true` carries the audio channel: one
//! end of a socketpair, passed with the line (`SCM_RIGHTS`; see
//! [`crate::audio`]).
//!
//! Fields may be added to any message in later versions; readers ignore
//! the ones they don't know.

use serde::{Deserialize, Serialize};

/// Bumped when a change would break existing readers.
pub const PROTOCOL_VERSION: u32 = 1;

/// How long a [`Request::CaptureHotkey`] waits without a `timeout_ms`.
pub const CAPTURE_TIMEOUT_DEFAULT_MS: u64 = 10_000;
/// The longest a [`Request::CaptureHotkey`] waits; longer timeouts are
/// cut to this.
pub const CAPTURE_TIMEOUT_MAX_MS: u64 = 60_000;

/// A request to nioxd.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// Reply: [`Message::Status`].
    Status,
    /// Move keyboard/mouse focus. Reply: [`Message::Ok`] or
    /// [`Message::Error`] (e.g. the client isn't connected).
    Focus { target: Target },
    /// Reply: [`Message::Status`], then an [`Message::Event`] for every
    /// change after it, until the connection closes.
    Subscribe,
    /// Re-read the config file and apply it, as on `SIGHUP`. Reply:
    /// [`Message::Reloaded`], or [`Message::Error`] if the config is
    /// invalid (the running config is kept).
    Reload,
    /// Ask for the audio channel. Reply: [`Message::Ok`]. nioxd grants it
    /// to one connection at a time (see ARCHITECTURE.md), and tells this
    /// one with [`Event::Audio`] whenever it gets or loses the channel,
    /// for as long as the connection is open.
    Audio,
    /// Read the config file's editable part. Reply: [`Message::Config`],
    /// or [`Message::Error`] if the file can't be read or is invalid.
    Config,
    /// Edit the config file, then reload it. `revision` is the
    /// [`ConfigView::revision`] the edits were made against; `edits` are
    /// applied in order, all or none. Reply: [`Message::Edited`], or
    /// [`Message::Error`] if the file changed since `revision` or the
    /// result is invalid, in which case the file is left as it was.
    Edit { revision: String, edits: Vec<Edit> },
    /// Report the next key combination pressed on this machine's
    /// keyboards (see the module docs). Reply: [`Message::Hotkey`], or
    /// [`Message::Error`] on a timeout or if this machine hosts no
    /// clients.
    CaptureHotkey {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
}

/// One change to the config file, in an [`Request::Edit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Edit {
    /// Add a peer, after the others.
    AddPeer { peer: PeerConfig },
    /// Change the given fields of the peer named `name`.
    SetPeer { name: String, changes: PeerChanges },
    /// Remove the peer named `name`.
    RemovePeer { name: String },
    /// Set a field outside the peers.
    Set(Setting),
}

/// A field outside the peers and its new value; `None` (`null`) removes
/// it from the file, so its default applies. On the wire,
/// `{"field":"audio.mode","value":"follow-focus"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", content = "value")]
pub enum Setting {
    #[serde(rename = "niox.enabled")]
    NioxEnabled(Option<bool>),
    #[serde(rename = "transport.port")]
    Port(Option<u16>),
    /// Evdev key codes: one key, or two (the second pressed while the
    /// first is held).
    #[serde(rename = "km.hotkey")]
    Hotkey(Option<Vec<u16>>),
    #[serde(rename = "audio.enabled")]
    AudioEnabled(Option<bool>),
    #[serde(rename = "audio.mode")]
    AudioMode(Option<AudioMode>),
    #[serde(rename = "audio.latency_ms")]
    AudioLatencyMs(Option<u64>),
}

impl Setting {
    /// Every field a [`Setting`] can set, by name.
    pub const FIELDS: [&str; 6] = [
        "niox.enabled",
        "transport.port",
        "km.hotkey",
        "audio.enabled",
        "audio.mode",
        "audio.latency_ms",
    ];
}

/// A peer as written in the config file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerConfig {
    pub name: String,
    /// An IP or hostname, with an optional port, as written.
    pub address: String,
    /// Base64, as `nioxctl pubkey` prints it on that machine.
    pub public_key: String,
    pub role: Role,
    /// For a client: keep it out of the hotkey's focus cycle while it
    /// stays connected (ignored for a host).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip: bool,
}

/// Which fields of a peer to change; absent ones are left as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerChanges {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<bool>,
}

/// The config file's editable part: everything but the private key, with
/// defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigView {
    /// Names this version of the file, for [`Request::Edit`].
    pub revision: String,
    pub port: u16,
    /// Evdev key codes.
    pub hotkey: Vec<u16>,
    /// `[niox] enabled`: whether this machine takes part at all. An
    /// older nioxd without it reads as on.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub audio: AudioSettings,
    /// In file order.
    pub peers: Vec<PeerConfig>,
}

/// Something nioxd sends: a reply, or an event after a `subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    Status(Status),
    Ok,
    /// The config was reloaded. `changes` describes what changed, one
    /// line each; empty if nothing did.
    Reloaded {
        changes: Vec<String>,
    },
    Config(ConfigView),
    /// The edit was written and the config reloaded: `revision` is the
    /// file's new one, and `changes` what the reload changed.
    Edited {
        revision: String,
        changes: Vec<String>,
    },
    /// The keys of a captured combination, as evdev codes in the order
    /// they were pressed.
    Hotkey {
        keys: Vec<u16>,
    },
    Error {
        message: String,
        /// The config field the error is about, if it's about one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field: Option<String>,
        /// An edit was refused because the config file changed since the
        /// revision it was made against.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stale: bool,
    },
    Event(Event),
}

impl Message {
    /// An [`Message::Error`] about nothing in particular.
    pub fn error(message: impl Into<String>) -> Self {
        Self::Error {
            message: message.into(),
            field: None,
            stale: false,
        }
    }
}

/// What a successful edit did: [`Message::Edited`]'s fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edited {
    /// The config file's new revision.
    pub revision: String,
    /// What the reload changed, one line each.
    pub changes: Vec<String>,
}

impl From<Edited> for Message {
    fn from(e: Edited) -> Self {
        Self::Edited {
            revision: e.revision,
            changes: e.changes,
        }
    }
}

/// Why nioxd refused a request: what [`Message::Error`] carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Refusal {
    pub message: String,
    pub field: Option<String>,
    pub stale: bool,
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self {
            message,
            ..Self::default()
        }
    }
}

impl From<Refusal> for Message {
    fn from(r: Refusal) -> Self {
        Self::Error {
            message: r.message,
            field: r.field,
            stale: r.stale,
        }
    }
}

/// A change since the last status or event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// Focus moved.
    Focus { focus: Target },
    /// A peer's status changed.
    Peer(PeerStatus),
    /// Something else changed (e.g. the peer list, after a config
    /// reload): the full new status.
    Status(Status),
    /// This connection got the audio channel (which comes with the line),
    /// or lost it (nioxd closes its end too). Only sent after an `audio`
    /// request.
    Audio { granted: bool },
}

/// Where keyboard/mouse focus is: this machine, or one of its clients by
/// configured name. On the wire, `"host"` or `{"client":"<name>"}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Host,
    Client(String),
}

/// An older nioxd that never sent `enabled` was always on.
fn default_enabled() -> bool {
    true
}

/// nioxd's status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// nioxd's version.
    pub version: String,
    /// [`PROTOCOL_VERSION`] as nioxd knows it.
    pub protocol: u32,
    /// This machine's public key, for listing in peers' configs.
    pub public_key: String,
    /// The UDP port the transport listens on.
    pub port: u16,
    /// Whether this machine takes part at all (`[niox] enabled`). While
    /// off, nioxd holds no input devices or peer sessions and publishes
    /// every peer as disconnected; it still answers here, so it can be
    /// turned back on. An older nioxd without it reads as on.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Where focus is; absent when this machine hosts no clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<Target>,
    /// Every configured peer, in config order.
    pub peers: Vec<PeerStatus>,
    /// The config's audio settings, which niox-session applies. An older
    /// nioxd without them reads as the defaults.
    #[serde(default)]
    pub audio: AudioSettings,
}

/// The config's `[audio]` table, as niox-session needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSettings {
    pub enabled: bool,
    pub mode: AudioMode,
    /// The latency target for clients' audio played on this machine.
    pub latency_ms: u64,
}

impl Default for AudioSettings {
    /// The config's defaults.
    fn default() -> Self {
        Self {
            enabled: true,
            mode: AudioMode::AlwaysMix,
            latency_ms: 200,
        }
    }
}

/// Which clients a host plays: all of them, or only the focused one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioMode {
    AlwaysMix,
    FollowFocus,
}

impl AudioMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioMode::AlwaysMix => "always-mix",
            AudioMode::FollowFocus => "follow-focus",
        }
    }
}

impl Status {
    pub fn peer(&self, name: &str) -> Option<&PeerStatus> {
        self.peers.iter().find(|p| p.name == name)
    }
}

/// One configured peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerStatus {
    pub name: String,
    /// As configured: an IP or hostname, with an optional port.
    pub address: String,
    /// The peer's role relative to this machine.
    pub role: Role,
    /// An encrypted session with the peer is up.
    pub connected: bool,
    /// For a client: it is connected, ready to take focus, and not
    /// skipped in the hotkey's focus cycle. Always false for a host.
    pub in_focus_cycle: bool,
    /// For a client: it is connected and ready to take focus, even if
    /// `skip` keeps it out of the hotkey's cycle. Always false for a
    /// host. An older nioxd without it omits it; [`PeerStatus::is_ready`]
    /// falls back to `in_focus_cycle`.
    #[serde(default)]
    pub ready: bool,
    /// For a client: kept out of the hotkey's focus cycle while staying
    /// connected. Always false for a host. An older nioxd without it
    /// reads as false.
    #[serde(default)]
    pub skip: bool,
    /// For a host: its focus is on this machine, so this machine is
    /// playing its input. Always false for a client. An older nioxd
    /// without it reads as false.
    #[serde(default)]
    pub focused: bool,
}

impl PeerStatus {
    /// Whether this client is ready to take focus, falling back to
    /// `in_focus_cycle` for an older nioxd that didn't send `ready`.
    pub fn is_ready(&self) -> bool {
        self.ready || self.in_focus_cycle
    }
}

/// A peer's role relative to this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The peer drives this machine's keyboard/mouse.
    Host,
    /// This machine drives the peer's keyboard/mouse.
    Client,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Host => "host",
            Role::Client => "client",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip<T>(value: &T, json: &str)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_string(value).unwrap(), json);
        assert_eq!(&serde_json::from_str::<T>(json).unwrap(), value);
    }

    #[test]
    fn requests() {
        roundtrip(&Request::Status, r#"{"cmd":"status"}"#);
        roundtrip(&Request::Subscribe, r#"{"cmd":"subscribe"}"#);
        roundtrip(&Request::Reload, r#"{"cmd":"reload"}"#);
        roundtrip(&Request::Audio, r#"{"cmd":"audio"}"#);
        roundtrip(
            &Request::CaptureHotkey { timeout_ms: None },
            r#"{"cmd":"capture_hotkey"}"#,
        );
        roundtrip(
            &Request::CaptureHotkey {
                timeout_ms: Some(5000),
            },
            r#"{"cmd":"capture_hotkey","timeout_ms":5000}"#,
        );
        roundtrip(
            &Request::Focus {
                target: Target::Host,
            },
            r#"{"cmd":"focus","target":"host"}"#,
        );
        roundtrip(
            &Request::Focus {
                target: Target::Client("host".into()),
            },
            r#"{"cmd":"focus","target":{"client":"host"}}"#,
        );
    }

    #[test]
    fn edits() {
        let edit = |edits: Vec<Edit>, json: &str| {
            roundtrip(
                &Request::Edit {
                    revision: "r".into(),
                    edits,
                },
                &format!(r#"{{"cmd":"edit","revision":"r","edits":[{json}]}}"#),
            );
        };
        edit(
            vec![Edit::Set(Setting::NioxEnabled(Some(false)))],
            r#"{"op":"set","field":"niox.enabled","value":false}"#,
        );
        edit(
            vec![Edit::Set(Setting::AudioMode(Some(AudioMode::FollowFocus)))],
            r#"{"op":"set","field":"audio.mode","value":"follow-focus"}"#,
        );
        edit(
            vec![Edit::Set(Setting::Hotkey(Some(vec![125, 41])))],
            r#"{"op":"set","field":"km.hotkey","value":[125,41]}"#,
        );
        edit(
            vec![Edit::Set(Setting::AudioLatencyMs(None))],
            r#"{"op":"set","field":"audio.latency_ms","value":null}"#,
        );
        edit(
            vec![Edit::Set(Setting::Port(Some(4800)))],
            r#"{"op":"set","field":"transport.port","value":4800}"#,
        );
        edit(
            vec![Edit::Set(Setting::AudioEnabled(Some(false)))],
            r#"{"op":"set","field":"audio.enabled","value":false}"#,
        );
        edit(
            vec![Edit::AddPeer {
                peer: PeerConfig {
                    name: "desk".into(),
                    address: "10.0.0.2".into(),
                    public_key: "k".into(),
                    role: Role::Host,
                    skip: false,
                },
            }],
            r#"{"op":"add_peer","peer":{"name":"desk","address":"10.0.0.2","public_key":"k","role":"host"}}"#,
        );
        edit(
            vec![Edit::AddPeer {
                peer: PeerConfig {
                    name: "desk".into(),
                    address: "10.0.0.2".into(),
                    public_key: "k".into(),
                    role: Role::Client,
                    skip: true,
                },
            }],
            r#"{"op":"add_peer","peer":{"name":"desk","address":"10.0.0.2","public_key":"k","role":"client","skip":true}}"#,
        );
        edit(
            vec![Edit::SetPeer {
                name: "desk".into(),
                changes: PeerChanges {
                    address: Some("desk.lan".into()),
                    skip: Some(true),
                    ..PeerChanges::default()
                },
            }],
            r#"{"op":"set_peer","name":"desk","changes":{"address":"desk.lan","skip":true}}"#,
        );
        edit(
            vec![Edit::RemovePeer {
                name: "desk".into(),
            }],
            r#"{"op":"remove_peer","name":"desk"}"#,
        );
        roundtrip(&Request::Config, r#"{"cmd":"config"}"#);
        // Every field is named in FIELDS.
        for field in Setting::FIELDS {
            let json = format!(r#"{{"field":"{field}","value":null}}"#);
            serde_json::from_str::<Setting>(&json).unwrap();
        }
        assert!(
            serde_json::from_str::<Setting>(r#"{"field":"identity.private_key","value":"x"}"#)
                .is_err()
        );
    }

    #[test]
    fn messages() {
        let peer = PeerStatus {
            name: "desk".into(),
            address: "192.168.1.20".into(),
            role: Role::Client,
            connected: true,
            in_focus_cycle: false,
            ready: false,
            skip: false,
            focused: false,
        };
        roundtrip(&Message::Ok, r#"{"type":"ok"}"#);
        roundtrip(
            &Message::Reloaded {
                changes: vec!["hotkey changed".into()],
            },
            r#"{"type":"reloaded","changes":["hotkey changed"]}"#,
        );
        roundtrip(
            &Message::Hotkey {
                keys: vec![125, 41],
            },
            r#"{"type":"hotkey","keys":[125,41]}"#,
        );
        roundtrip(
            &Message::error("nope"),
            r#"{"type":"error","message":"nope"}"#,
        );
        roundtrip(
            &Message::Error {
                message: "stale".into(),
                field: Some("audio.mode".into()),
                stale: true,
            },
            r#"{"type":"error","message":"stale","field":"audio.mode","stale":true}"#,
        );
        roundtrip(
            &Message::Edited {
                revision: "r".into(),
                changes: vec![],
            },
            r#"{"type":"edited","revision":"r","changes":[]}"#,
        );
        roundtrip(
            &Message::Config(ConfigView {
                revision: "r".into(),
                port: 4777,
                hotkey: vec![125, 41],
                enabled: true,
                audio: AudioSettings::default(),
                peers: vec![PeerConfig {
                    name: "desk".into(),
                    address: "desk.lan".into(),
                    public_key: "k".into(),
                    role: Role::Client,
                    skip: false,
                }],
            }),
            r#"{"type":"config","revision":"r","port":4777,"hotkey":[125,41],"enabled":true,"audio":{"enabled":true,"mode":"always-mix","latency_ms":200},"peers":[{"name":"desk","address":"desk.lan","public_key":"k","role":"client"}]}"#,
        );
        roundtrip(
            &Message::Event(Event::Focus {
                focus: Target::Client("desk".into()),
            }),
            r#"{"type":"event","event":"focus","focus":{"client":"desk"}}"#,
        );
        roundtrip(
            &Message::Event(Event::Audio { granted: true }),
            r#"{"type":"event","event":"audio","granted":true}"#,
        );
        roundtrip(
            &Message::Event(Event::Peer(peer.clone())),
            r#"{"type":"event","event":"peer","name":"desk","address":"192.168.1.20","role":"client","connected":true,"in_focus_cycle":false,"ready":false,"skip":false,"focused":false}"#,
        );
        let status = Status {
            version: "0.1.0".into(),
            protocol: PROTOCOL_VERSION,
            public_key: "k".into(),
            port: 4777,
            enabled: true,
            focus: None,
            peers: vec![peer],
            audio: AudioSettings {
                enabled: false,
                mode: AudioMode::FollowFocus,
                latency_ms: 120,
            },
        };
        roundtrip(
            &Message::Status(status),
            r#"{"type":"status","version":"0.1.0","protocol":1,"public_key":"k","port":4777,"enabled":true,"peers":[{"name":"desk","address":"192.168.1.20","role":"client","connected":true,"in_focus_cycle":false,"ready":false,"skip":false,"focused":false}],"audio":{"enabled":false,"mode":"follow-focus","latency_ms":120}}"#,
        );
    }

    #[test]
    fn status_without_audio_reads_as_the_defaults() {
        let status: Status = serde_json::from_str(
            r#"{"version":"0.1.0","protocol":1,"public_key":"k","port":4777,"peers":[]}"#,
        )
        .unwrap();
        assert_eq!(status.audio, AudioSettings::default());
        // And without `enabled`, it was on.
        assert!(status.enabled);
    }

    #[test]
    fn peer_without_newer_fields_reads_as_defaults() {
        let host: PeerStatus = serde_json::from_str(
            r#"{"name":"office","address":"o","role":"host","connected":true,"in_focus_cycle":false}"#,
        )
        .unwrap();
        assert!(!host.focused);
        assert!(!host.skip);
        assert!(!host.is_ready());

        // An older nioxd only sent `in_focus_cycle: true` for a ready client.
        let client: PeerStatus = serde_json::from_str(
            r#"{"name":"desk","address":"d","role":"client","connected":true,"in_focus_cycle":true}"#,
        )
        .unwrap();
        assert!(client.is_ready());
        assert!(!client.skip);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let m: Message = serde_json::from_str(r#"{"type":"ok","later":1}"#).unwrap();
        assert_eq!(m, Message::Ok);
    }
}
