//! Keyboard/mouse: niox-km's state machines wired to the local devices and
//! the transport.
//!
//! Every peer is handled by the role the config gives it. For peers with
//! role `client`, this machine is the host ([`host`]): it grabs its
//! keyboards and mice and sends them to whichever client has focus. For
//! peers with role `host`, this machine is their client ([`client`]): it
//! plays what each sends into a virtual device. A machine can be both.
//!
//! The hot paths stay on one thread each, with no channel hop: a capture
//! thread runs read → hotkey/focus → encrypt → send, and the transport's
//! driver thread runs receive → decrypt → uinput write.
//!
//! # Reloading
//!
//! [`Km::reload`] applies a new config in place: [`reload::diff`] works
//! out what changed, and [`Running::apply`] carries it out. Peers are
//! matched by public key: one whose key is unchanged keeps its session
//! even if its name, address, or role changed. Removed peers are released
//! (anything held on a focused client is let go first) and dropped from
//! the transport, and new ones start handshaking. A hotkey change takes
//! effect once the old hotkey's keys are up. A new identity or port can't be
//! applied to a running transport, so those restart KM as a whole.
//!
//! Turning niox off (`[niox] enabled = false`) shuts the running KM
//! down entirely — grabs released, virtual devices destroyed, sessions
//! dropped, the audio relay's handle cleared — while nioxd itself stays
//! up serving the control socket, so turning it back on is a reload
//! that starts KM again from the last applied config. While off,
//! reloads and edits only update the stored config and the published
//! status.
//!
//! Audio bodies don't touch KM: the transport handler passes them
//! straight to the [`Relay`] (see [`crate::audio`]), which also follows
//! the transport through restarts.
//!
//! # Locks
//!
//! Locks are taken in the order [`Km`]'s state → [`Router`] →
//! [`host::State`], never the reverse. The transport's handler takes the
//! last two, so nothing may hold them while waiting on the transport
//! (adding or removing a peer, or dropping the endpoint).

mod client;
mod host;
mod reload;

use std::collections::HashMap;
use std::net::UdpSocket;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context as _;
use niox_config::{Config, Role};
use niox_ipc::protocol::PROTOCOL_VERSION;
use niox_ipc::{self as ipc, PeerStatus, Publisher, Status};
use niox_km::device::Stop;
use niox_km::{Message, Target};
use niox_transport::{
    Endpoint, EndpointConfig, Event, Handle, PeerId, PeerSpec, SendError, Subsystem,
};
use tracing::{debug, error, info};

use crate::audio::Relay;

/// Running KM, which can be reloaded with a new config.
#[derive(Debug)]
pub struct Km {
    state: Mutex<KmState>,
    publisher: Publisher,
    relay: Arc<Relay>,
    /// Triggered when something fails that only a restart can fix.
    fatal: Stop,
}

/// KM's state under one lock: the running endpoint, if niox is on, and
/// the last applied config, which is also the config to start from
/// when it's turned back on.
#[derive(Debug)]
struct KmState {
    running: Option<Running>,
    config: Config,
    /// Set once shutting down for good; distinct from being off, so a
    /// reload racing the exit is refused rather than reviving KM.
    stopped: bool,
}

/// KM for one transport endpoint.
#[derive(Debug)]
struct Running {
    config: Config,
    /// The transport id of each configured peer, in config order.
    ids: Vec<PeerId>,
    router: Arc<Mutex<Router>>,
    host: Option<host::Host>,
    endpoint: Endpoint,
}

/// What the transport handler needs to send each peer's events to the
/// right place.
#[derive(Debug)]
struct Router {
    peers: HashMap<PeerId, Routed>,
    /// Present while this machine hosts any clients.
    host: Option<Arc<Mutex<host::State>>>,
    hosts: client::Hosts,
}

/// A configured peer, as the transport handler sees it.
#[derive(Debug, Clone, Copy)]
struct Routed {
    role: Role,
    /// Its place in the config, and so in the published status's peers.
    index: usize,
}

/// Each configured peer's id, mapped to how it's routed.
fn routes(ids: &[PeerId], config: &Config) -> HashMap<PeerId, Routed> {
    ids.iter()
        .zip(&config.peers)
        .enumerate()
        .map(|(index, (&id, p))| {
            (
                id,
                Routed {
                    role: p.role,
                    index,
                },
            )
        })
        .collect()
}

/// What running KM adds to the published status.
pub struct Live<'a> {
    handle: &'a Handle,
    /// The transport id of each configured peer, in config order.
    ids: &'a [PeerId],
    host: Option<&'a host::Host>,
    hosts: &'a client::Hosts,
}

/// The status nioxd publishes for `config`. Without `live` (before KM
/// starts, or while it restarts) every peer is disconnected and there's
/// no focus.
pub fn status(config: &Config, live: Option<&Live<'_>>) -> Status {
    let host = live.and_then(|l| l.host);
    Status {
        version: env!("CARGO_PKG_VERSION").into(),
        protocol: PROTOCOL_VERSION,
        public_key: config.identity.public_key.to_string(),
        port: config.transport.port,
        enabled: config.niox.enabled,
        focus: live.zip(host).map(|(l, h)| h.focus(l.handle)),
        peers: config
            .peers
            .iter()
            .enumerate()
            .map(|(index, p)| {
                let id = live.and_then(|l| Some((l.handle, *l.ids.get(index)?)));
                let ready = p.role == Role::Client
                    && host.zip(id).is_some_and(|(h, (_, id))| h.is_ready(id));
                let skip = p.role == Role::Client && p.skip;
                PeerStatus {
                    name: p.name.clone(),
                    address: p.address.to_string(),
                    role: ipc_role(p.role),
                    connected: id.is_some_and(|(handle, id)| handle.is_up(id)),
                    in_focus_cycle: ready && !skip,
                    ready,
                    skip,
                    focused: live
                        .zip(id)
                        .is_some_and(|(l, (_, id))| l.hosts.is_focused(id)),
                }
            })
            .collect(),
        audio: audio_settings(&config.audio),
    }
}

/// The config's audio settings, as published for niox-session.
pub(crate) fn audio_settings(audio: &niox_config::Audio) -> ipc::AudioSettings {
    ipc::AudioSettings {
        enabled: audio.enabled,
        mode: match audio.mode {
            niox_config::AudioMode::AlwaysMix => ipc::AudioMode::AlwaysMix,
            niox_config::AudioMode::FollowFocus => ipc::AudioMode::FollowFocus,
        },
        latency_ms: u64::try_from(audio.latency.as_millis()).unwrap_or(u64::MAX),
    }
}

impl Km {
    /// Starts the transport and, if any peer is a client, grabs the local
    /// keyboards and mice — unless the config turns niox off, in which
    /// case nothing is started. Focus and peer changes are published to
    /// `publisher`. `fatal` is triggered if a worker thread panics, or a
    /// reload can't be applied; [`Km::shutdown`] then stops everything.
    pub fn start(
        config: Config,
        fatal: &Stop,
        publisher: &Publisher,
        relay: &Arc<Relay>,
    ) -> anyhow::Result<Self> {
        // Off in the config: no transport, grabs, or devices — just the
        // stored config and a published off status, ready to be turned
        // back on by a reload.
        let running = if config.niox.enabled {
            Some(Running::start(
                config.clone(),
                None,
                fatal,
                publisher,
                relay,
            )?)
        } else {
            publisher.update(|s| *s = status(&config, None));
            None
        };
        Ok(Self {
            state: Mutex::new(KmState {
                running,
                config,
                stopped: false,
            }),
            publisher: publisher.clone(),
            relay: Arc::clone(relay),
            fatal: fatal.clone(),
        })
    }

    /// Applies `config` in place (see the module docs) and returns what
    /// changed, one line each. On an error KM may be half-applied, so
    /// `fatal` is triggered: nioxd exits and its service manager restarts
    /// it with the new config.
    pub fn reload(&self, config: Config) -> anyhow::Result<Vec<String>> {
        let result = {
            let mut state = lock(&self.state);
            if state.stopped {
                anyhow::bail!("nioxd is stopping");
            }
            self.apply_config(&mut state, config)
        };
        if let Err(e) = &result {
            error!("{e:#}; exiting, to be restarted with the new config");
            self.fatal.trigger();
        }
        result
    }

    /// Applies `config` with KM's state locked: turning niox off or on,
    /// or applying it in place to a running KM.
    fn apply_config(&self, state: &mut KmState, config: Config) -> anyhow::Result<Vec<String>> {
        if !config.niox.enabled {
            // Off: shut the endpoint down (which releases the grabs,
            // destroys the virtual devices, and clears the audio
            // relay's handle), then keep only the config and an off
            // status. Peers and settings are still described, from the
            // ids the running KM had or, already off, synthetic ones.
            let was_on = state.running.is_some();
            let (old_ids, next_id) = match &state.running {
                Some(running) => (running.ids.clone(), running.endpoint.next_peer_id()),
                None => synthetic_ids(&state.config),
            };
            let (mut changes, _) = describe_changes(&state.config, &old_ids, next_id, &config);
            if let Some(running) = state.running.take() {
                running.shutdown(&self.relay);
            }
            state.config = config.clone();
            self.publisher.update(|s| *s = status(&config, None));
            if was_on {
                changes.push(
                    "niox turned off; input devices released, peer sessions dropped, \
                     audio stopped"
                        .into(),
                );
            }
            return Ok(changes);
        }
        if state.running.is_none() {
            // On again: start KM from the new config (which may also
            // carry edits made while off).
            let (old_ids, next_id) = synthetic_ids(&state.config);
            let (mut changes, _) = describe_changes(&state.config, &old_ids, next_id, &config);
            let socket = if config.transport.port != state.config.transport.port {
                let port = config.transport.port;
                Some(Endpoint::bind(port).with_context(|| {
                    format!("binding UDP port {port}; keeping the running config")
                })?)
            } else {
                None
            };
            let running = Running::start(
                config.clone(),
                socket,
                &self.fatal,
                &self.publisher,
                &self.relay,
            )?;
            state.running = Some(running);
            state.config = config;
            changes.push("niox turned on; peer sessions restarting".into());
            return Ok(changes);
        }

        let running = state.running.as_mut().expect("checked above");
        let identity_changed = running.config.identity.public_key != config.identity.public_key;
        let port = config.transport.port;
        let port_changed = running.config.transport.port != port;
        if identity_changed || port_changed {
            // Bind a new port before letting go of the old one, so a port
            // that's taken leaves the running config untouched. (The same
            // port can only be bound once the old endpoint is gone.)
            let socket = if port_changed {
                Some(Endpoint::bind(port).with_context(|| {
                    format!("binding UDP port {port}; keeping the running config")
                })?)
            } else {
                None
            };
            self.restart(state, config, socket)
        } else {
            let applied = config.clone();
            let changes = running.apply(config, &self.fatal, &self.publisher);
            if changes.is_ok() {
                state.config = applied;
            }
            changes
        }
    }

    /// Restarts KM with a new identity or port.
    fn restart(
        &self,
        state: &mut KmState,
        config: Config,
        socket: Option<UdpSocket>,
    ) -> anyhow::Result<Vec<String>> {
        let Some(old) = state.running.take() else {
            return Ok(Vec::new());
        };
        let mut changes = Vec::new();
        if old.config.identity.public_key != config.identity.public_key {
            changes.push(format!(
                "identity changed (public key {})",
                config.identity.public_key
            ));
        }
        if old.config.transport.port != config.transport.port {
            changes.push(format!(
                "port changed from {} to {}",
                old.config.transport.port, config.transport.port
            ));
        }
        changes.extend(audio_change(&old.config, &config));
        changes.push("all sessions restarted".into());
        info!("restarting keyboard/mouse for the new identity or port");
        old.shutdown(&self.relay);
        let running = Running::start(
            config.clone(),
            socket,
            &self.fatal,
            &self.publisher,
            &self.relay,
        )?;
        state.running = Some(running);
        state.config = config;
        Ok(changes)
    }

    /// Moves focus on a control request. Errors are for the requester.
    pub fn focus(&self, target: &ipc::Target) -> Result<(), String> {
        let state = lock(&self.state);
        if state.stopped {
            return Err("nioxd is stopping".into());
        }
        let Some(running) = state.running.as_ref() else {
            return Err("niox is turned off".into());
        };
        running.focus(target)
    }

    /// Starts a hotkey capture on a control request. Errors are for the
    /// requester.
    pub fn capture_hotkey(&self) -> Result<ipc::Capture, String> {
        let state = lock(&self.state);
        if state.stopped {
            return Err("nioxd is stopping".into());
        }
        let Some(running) = state.running.as_ref() else {
            return Err("niox is turned off".into());
        };
        match &running.host {
            Some(host) => Ok(host.capture_hotkey()),
            None => {
                Err("this machine hosts no clients, so nioxd doesn't read its keyboards".into())
            }
        }
    }

    /// Stops KM: the capture threads finish (releasing their grabs),
    /// anything held on a client is released there, and then the
    /// transport and every virtual device go away.
    pub fn shutdown(&self) {
        let running = {
            let mut state = lock(&self.state);
            state.stopped = true;
            state.running.take()
        };
        if let Some(running) = running {
            running.shutdown(&self.relay);
        }
    }
}

impl Running {
    /// Binds the transport (unless given a `socket`), starts it, and grabs
    /// the local devices if any peer is a client.
    fn start(
        config: Config,
        socket: Option<UdpSocket>,
        fatal: &Stop,
        publisher: &Publisher,
        relay: &Arc<Relay>,
    ) -> anyhow::Result<Self> {
        let ids: Vec<PeerId> = (0..config.peers.len()).map(PeerId::new).collect();
        // The handler updates published peers by their place in this
        // config, so the status must have its shape before any event.
        let initial = status(&config, None);
        publisher.update(|s| *s = initial);
        let router = Arc::new(Mutex::new(Router {
            peers: routes(&ids, &config),
            host: None,
            hosts: client::Hosts::default(),
        }));
        lock(&router)
            .hosts
            .set(peers_with_role(&ids, &config, Role::Host));

        let socket = match socket {
            Some(socket) => socket,
            None => Endpoint::bind(config.transport.port)
                .with_context(|| format!("binding UDP port {}", config.transport.port))?,
        };
        let endpoint = Endpoint::start(
            socket,
            EndpointConfig::from_config(&config),
            handler(Arc::clone(&router), publisher.clone(), Arc::clone(relay)),
        )
        .context("starting the transport")?;
        relay.set_handle(Some(endpoint.handle()));
        info!(addr = %endpoint.local_addr(), "transport listening");

        let mut running = Self {
            config,
            ids,
            router,
            host: None,
            endpoint,
        };
        running.set_clients(fatal, publisher)?;
        running.publish(publisher);
        Ok(running)
    }

    /// Applies a config with the same identity and port.
    fn apply(
        &mut self,
        config: Config,
        fatal: &Stop,
        publisher: &Publisher,
    ) -> anyhow::Result<Vec<String>> {
        if config.km.hotkey != self.config.km.hotkey
            && let Some(host) = &self.host
        {
            host.set_hotkey(config.km.hotkey);
        }
        let (changes, diff) = describe_changes(
            &self.config,
            &self.ids,
            self.endpoint.next_peer_id(),
            &config,
        );
        self.config = config;
        self.ids.clone_from(&diff.ids);

        // KM first, while removed peers' sessions are still up: release
        // whatever is held on them, and route new peers' events (by the ids
        // they're about to get) before they can connect.
        {
            let mut router = lock(&self.router);
            router.peers = routes(&self.ids, &self.config);
            router
                .hosts
                .set(peers_with_role(&self.ids, &self.config, Role::Host));
            // In the same step as the routes, since the handler updates
            // published peers by their place in the config.
            self.publish_with(publisher, &router.hosts);
        }
        self.set_clients(fatal, publisher)?;

        // Then the transport.
        for (id, p) in &diff.removed {
            self.endpoint
                .remove_peer(*id)
                .with_context(|| format!("removing peer {:?}", p.name))?;
        }
        for k in diff.kept.iter().filter(|k| k.updated(&self.config)) {
            let p = k.peer(&self.config);
            self.endpoint
                .update_peer(k.id, &p.name, p.address.clone())
                .with_context(|| format!("updating peer {:?}", p.name))?;
        }
        for &index in &diff.added {
            let (id, p) = (self.ids[index], &self.config.peers[index]);
            let got = self
                .endpoint
                .add_peer(PeerSpec {
                    name: p.name.clone(),
                    public_key: p.public_key,
                    address: p.address.clone(),
                })
                .with_context(|| format!("adding peer {:?}", p.name))?;
            anyhow::ensure!(got == id, "peer {:?} got an unexpected id", p.name);
        }

        self.publish(publisher);
        Ok(changes)
    }

    /// Brings the host side in line with the configured clients: starting
    /// it for the first client, updating its clients, or stopping it once
    /// there are none.
    fn set_clients(&mut self, fatal: &Stop, publisher: &Publisher) -> anyhow::Result<()> {
        let handle = self.endpoint.handle();
        let clients: Vec<(PeerId, bool)> = self
            .ids
            .iter()
            .zip(&self.config.peers)
            .filter(|(_, p)| p.role == Role::Client)
            .map(|(&id, p)| (id, p.skip))
            .collect();
        if clients.is_empty() {
            if let Some(host) = self.host.take() {
                host.set_clients(&handle, Vec::new());
                lock(&self.router).host = None;
                host.shutdown();
                info!("no clients configured; released the local keyboards and mice");
            }
            return Ok(());
        }
        if self.host.is_none() {
            let mut host = host::Host::new(self.config.km.hotkey, publisher.clone())?;
            host.start(handle.clone(), fatal)?;
            lock(&self.router).host = Some(host.state());
            self.host = Some(host);
        }
        if let Some(host) = &self.host {
            // Whether each session is up is read under the router lock, which
            // the transport handler holds while it delivers Up and Down: one
            // that lands before this is in the snapshot (the transport marks
            // a peer up before delivering its Up), and one after reaches the
            // host side through the handler. Reading it earlier would lose an
            // Up delivered while the host side was being created (e.g. both
            // machines booting at once), leaving that client never sent
            // capabilities.
            let _router = lock(&self.router);
            let clients = clients
                .into_iter()
                .map(|(peer, skip)| host::ClientTarget {
                    peer,
                    up: handle.is_up(peer),
                    skip,
                })
                .collect();
            host.set_clients(&handle, clients);
        }
        Ok(())
    }

    fn focus(&self, target: &ipc::Target) -> Result<(), String> {
        let Some(host) = &self.host else {
            return Err("this machine hosts no clients".into());
        };
        let handle = self.endpoint.handle();
        let km_target = match target {
            ipc::Target::Host => Target::Host,
            ipc::Target::Client(name) => {
                match self.config.peers.iter().position(|p| p.name == *name) {
                    Some(i) if self.config.peers[i].role == Role::Client => {
                        Target::Client(self.ids[i])
                    }
                    _ => return Err(format!("no client named {name:?}")),
                }
            }
        };
        host.set_focus(&handle, km_target)
            .map_err(|_| match target {
                ipc::Target::Client(name) => {
                    format!("client {name:?} isn't connected and ready for input")
                }
                ipc::Target::Host => "the host can't take focus".into(),
            })
    }

    /// Publishes the full status. It's built before the publisher is
    /// locked: building it locks the host state, and a host step holding
    /// that publishes focus changes.
    fn publish(&self, publisher: &Publisher) {
        let router = lock(&self.router);
        self.publish_with(publisher, &router.hosts);
    }

    /// [`Running::publish`] with the router already locked.
    fn publish_with(&self, publisher: &Publisher, hosts: &client::Hosts) {
        let status = self.status(hosts);
        publisher.update(|s| *s = status);
    }

    /// The full status, as of now.
    fn status(&self, hosts: &client::Hosts) -> Status {
        let handle = self.endpoint.handle();
        let live = Live {
            handle: &handle,
            ids: &self.ids,
            host: self.host.as_ref(),
            hosts,
        };
        status(&self.config, Some(&live))
    }

    fn shutdown(self, relay: &Relay) {
        relay.set_handle(None);
        if let Some(host) = self.host {
            host.shutdown();
        }
        // The transport's handler owns the client-side virtual devices
        // (through the router); destroying them releases anything still
        // held.
        drop(self.endpoint);
    }
}

/// What reloading from `old` to `new` changes, as lines for the reply
/// and the log, with the peer diff itself for [`Running::apply`] to
/// carry out. Used while running, and while off (with `old_ids` from
/// [`synthetic_ids`]) just to describe edits made in the dark.
fn describe_changes(
    old: &Config,
    old_ids: &[PeerId],
    next_id: PeerId,
    new: &Config,
) -> (Vec<String>, reload::Diff) {
    let mut changes = Vec::new();
    if new.km.hotkey != old.km.hotkey {
        changes.push(format!("hotkey changed to {}", hotkey_str(new.km.hotkey)));
    }
    changes.extend(audio_change(old, new));
    let diff = reload::diff(old, old_ids, next_id, new);
    changes.extend(diff.describe(new));
    (changes, diff)
}

/// Peer ids for a config that isn't running: `0..n`, as a fresh
/// endpoint would number them. Only the diff's descriptions are read.
fn synthetic_ids(config: &Config) -> (Vec<PeerId>, PeerId) {
    let ids: Vec<PeerId> = (0..config.peers.len()).map(PeerId::new).collect();
    let next = PeerId::new(config.peers.len());
    (ids, next)
}

/// The line describing a change to the audio settings, if any. nioxd
/// only publishes them; niox-session applies them.
fn audio_change(old: &Config, new: &Config) -> Option<String> {
    let a = &new.audio;
    (old.audio != *a).then(|| {
        format!(
            "audio settings changed (enabled {}, mode {}, latency {}ms)",
            a.enabled,
            a.mode.as_str(),
            a.latency.as_millis()
        )
    })
}

/// The transport handler: passes audio to the relay, routes KM events
/// by the peer's role, and publishes connection and readiness changes.
fn handler(
    router: Arc<Mutex<Router>>,
    publisher: Publisher,
    relay: Arc<Relay>,
) -> impl FnMut(&Handle, Event<'_>) + Send + 'static {
    move |handle, event| {
        let peer = match event {
            Event::Up(peer) | Event::Down(peer) | Event::Data { peer, .. } => peer,
        };
        match event {
            Event::Data {
                subsystem: Subsystem::Audio,
                body,
                ..
            } => return relay.deliver(handle, peer, body),
            Event::Data { subsystem, .. } if subsystem != Subsystem::Km => return,
            _ => {}
        }
        let mut router = lock(&router);
        let Some(&Routed { role, index }) = router.peers.get(&peer) else {
            // Removed by a reload; KM has already let it go.
            return;
        };
        let focus_moved = match role {
            Role::Client => {
                if let Some(state) = &router.host {
                    host::on_event(state, handle, event);
                }
                false
            }
            Role::Host => router.hosts.on_event(handle, event),
        };
        // Data from a host is mostly input frames, which change nothing
        // here; from a client it may be the acknowledgment that makes it
        // ready.
        let connected = match event {
            Event::Up(_) => Some(true),
            Event::Down(_) => Some(false),
            Event::Data { .. } if role == Role::Client || focus_moved => None,
            Event::Data { .. } => return,
        };
        let (ready, in_cycle) = router.host.as_ref().map_or((false, false), |s| {
            let s = lock(s);
            (s.is_ready(peer), s.in_focus_cycle(peer))
        });
        let focused = router.hosts.is_focused(peer);
        // Under the router lock, so a reload can't reorder the published
        // peers between reading `index` and using it.
        publisher.update(|s| {
            if let Some(p) = s.peers.get_mut(index) {
                if let Some(connected) = connected {
                    p.connected = connected;
                }
                p.ready = ready;
                p.in_focus_cycle = in_cycle;
                p.focused = focused;
            }
        });
    }
}

/// The ids of the configured peers with `role`, in config order.
fn peers_with_role<'a>(
    ids: &'a [PeerId],
    config: &'a Config,
    role: Role,
) -> impl Iterator<Item = PeerId> + 'a {
    ids.iter()
        .zip(&config.peers)
        .filter(move |(_, p)| p.role == role)
        .map(|(&id, _)| id)
}

pub(crate) fn ipc_role(role: Role) -> ipc::Role {
    match role {
        Role::Host => ipc::Role::Host,
        Role::Client => ipc::Role::Client,
    }
}

fn hotkey_str(hotkey: niox_config::Hotkey) -> String {
    match hotkey.key2 {
        Some(key2) => format!("[{}, {key2}]", hotkey.key1),
        None => format!("[{}]", hotkey.key1),
    }
}

/// Encodes and sends a KM message. Failures are logged at debug level
/// only: a peer that can't be reached is about to be declared down, and
/// per-frame warnings would flood the log until then.
fn send(handle: &Handle, buf: &mut Vec<u8>, peer: PeerId, message: &Message) {
    buf.clear();
    if let Err(e) = message.encode(buf) {
        error!(peer = %handle.peer_name(peer), "encoding a KM message: {e}");
        return;
    }
    match handle.send(peer, Subsystem::Km, buf) {
        Ok(()) => {}
        Err(SendError::NotConnected) => {}
        Err(e) => debug!(
            peer = %handle.peer_name(peer),
            "sending a KM message: {:#}",
            anyhow::Error::from(e)
        ),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A thread that panicked while holding the lock has already triggered
    // shutdown; the state is still consistent enough to release keys.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::{Duration, Instant};

    use niox_config::{
        Audio, DEFAULT_HOTKEY, Identity, Km as KmConfig, Peer, PeerAddress, PrivateKey, Transport,
    };

    use super::*;

    const WAIT: Duration = Duration::from_secs(10);

    /// A machine on loopback: its identity and its bound socket.
    struct Node {
        key: PrivateKey,
        socket: UdpSocket,
    }

    impl Node {
        fn new() -> Self {
            Self {
                key: PrivateKey::generate().unwrap(),
                socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
            }
        }

        fn port(&self) -> u16 {
            self.socket.local_addr().unwrap().port()
        }

        /// This node as a peer of another, at `address`. Role `host` on
        /// both sides keeps the host side (which grabs real devices) off.
        fn as_peer(&self, name: &str, address: &str) -> Peer {
            Peer {
                name: name.into(),
                address: PeerAddress::parse(address, 0).unwrap(),
                public_key: self.key.public_key(),
                role: Role::Host,
                skip: false,
            }
        }

        fn config(&self, peers: Vec<Peer>) -> Config {
            Config {
                identity: Identity {
                    private_key: self.key.clone(),
                    public_key: self.key.public_key(),
                },
                niox: Default::default(),
                transport: Transport { port: self.port() },
                km: KmConfig {
                    hotkey: DEFAULT_HOTKEY,
                },
                audio: Audio::default(),
                peers,
            }
        }

        fn start(&self, peers: Vec<Peer>) -> (Running, Publisher) {
            let config = self.config(peers);
            let publisher = Publisher::new(status(&config, None));
            let running = Running::start(
                config,
                Some(self.socket.try_clone().unwrap()),
                &Stop::new().unwrap(),
                &publisher,
                &Arc::new(Relay::default()),
            )
            .unwrap();
            (running, publisher)
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn reload_renames_and_readdresses_a_connected_peer_without_a_new_session() {
        let (a, b) = (Node::new(), Node::new());
        let (mut ra, pa) = a.start(vec![b.as_peer("b", &format!("127.0.0.1:{}", b.port()))]);
        let (rb, pb) = b.start(vec![a.as_peer("a", &format!("127.0.0.1:{}", a.port()))]);
        let (b_id, a_id) = (ra.ids[0], rb.ids[0]);
        wait_until("the session", || {
            ra.endpoint.is_up(b_id) && rb.endpoint.is_up(a_id)
        });

        // Keep watching B's side of the session from another thread
        // while A reloads: it must never go down.
        let handle = rb.endpoint.handle();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut downs = 0;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    downs += usize::from(!handle.is_up(a_id));
                    thread::sleep(Duration::from_millis(1));
                }
                downs
            })
        };

        let new = a.config(vec![b.as_peer("bee", &format!("localhost:{}", b.port()))]);
        let changes = ra.apply(new, &Stop::new().unwrap(), &pa).unwrap();
        assert_eq!(
            changes,
            [
                "peer \"b\" renamed to \"bee\"".to_string(),
                format!("peer \"bee\" address changed to localhost:{}", b.port()),
            ]
        );

        // Same id, same session: up straight away, with no handshake.
        assert_eq!(ra.ids, [b_id]);
        assert!(ra.endpoint.is_up(b_id));
        assert_eq!(&*ra.endpoint.peer_name(b_id), "bee");
        assert_eq!(ra.endpoint.peer_id("b"), None);
        let status = pa.status();
        assert_eq!(status.peers.len(), 1);
        assert_eq!(status.peers[0].name, "bee");
        assert_eq!(status.peers[0].address, format!("localhost:{}", b.port()));
        assert!(status.peers[0].connected);

        // Traffic keeps flowing on it, and neither side ever saw it drop.
        thread::sleep(Duration::from_millis(500));
        assert!(ra.endpoint.is_up(b_id));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(watcher.join().unwrap(), 0, "B saw the session go down");
        assert!(pb.status().peers[0].connected);

        let relay = Relay::default();
        ra.shutdown(&relay);
        rb.shutdown(&relay);
    }

    #[test]
    fn turning_niox_off_drops_the_session_and_on_restarts_it() {
        let (a, b) = (Node::new(), Node::new());
        let a_config = a.config(vec![b.as_peer("b", &format!("127.0.0.1:{}", b.port()))]);
        let b_config = b.config(vec![a.as_peer("a", &format!("127.0.0.1:{}", a.port()))]);
        // Both nodes bind their own ports through `Km::start`, so the
        // sockets they were numbered from can go.
        drop(a);
        drop(b);
        let (pa, pb) = (
            Publisher::new(status(&a_config, None)),
            Publisher::new(status(&b_config, None)),
        );
        let fatal_a = Stop::new().unwrap();
        let fatal_b = Stop::new().unwrap();
        let ka = Km::start(a_config.clone(), &fatal_a, &pa, &Arc::new(Relay::default())).unwrap();
        let kb = Km::start(b_config, &fatal_b, &pb, &Arc::new(Relay::default())).unwrap();
        wait_until("the session", || {
            pa.status().peers[0].connected && pb.status().peers[0].connected
        });

        // Off: the change says so, the status is off with the peer
        // disconnected, focus requests are refused, and B's side of
        // the session goes down on timeout.
        let mut off = a_config.clone();
        off.niox.enabled = false;
        let changes = ka.reload(off).unwrap();
        assert!(
            changes.iter().any(|c| c.starts_with("niox turned off")),
            "{changes:?}"
        );
        let status = pa.status();
        assert!(!status.enabled);
        assert!(!status.peers[0].connected);
        assert_eq!(status.focus, None);
        let refused = ka.focus(&ipc::Target::Host).unwrap_err();
        assert!(refused.contains("turned off"), "{refused}");
        wait_until("B to see A go down", || !pb.status().peers[0].connected);

        // On again: a fresh session comes up on its own.
        let changes = ka.reload(a_config).unwrap();
        assert!(
            changes.iter().any(|c| c.starts_with("niox turned on")),
            "{changes:?}"
        );
        assert!(pa.status().enabled);
        wait_until("the session to come back", || {
            pa.status().peers[0].connected && pb.status().peers[0].connected
        });

        ka.shutdown();
        kb.shutdown();
    }
}
