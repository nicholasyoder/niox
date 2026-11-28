//! The driver thread: receives every datagram, runs each peer's handshake
//! and liveness state machine, and calls the handler.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use niox_config::{PrivateKey, PublicKey};
use tracing::{debug, info, trace, warn};

use super::{
    EndpointConfig, Event, Handle, PeerError, PeerId, PeerSpec, SharedPeer, Timers, canonical, lock,
};
use crate::packet::{INIT_LEN, RESPONSE_LEN};
use crate::{
    Datagram, Error, Initiation, MAX_DATAGRAM, MAX_PAYLOAD, Opened, PROTOCOL_VERSION, Payload,
    PeerKey, Responded, Session, Timestamp, classify, initiate, respond,
};

/// Upper bound on one blocking receive, so a lost shutdown wakeup only
/// delays the exit.
const MAX_WAIT: Duration = Duration::from_secs(1);

/// How many of a peer's inits the tie-break winner ignores before
/// answering one anyway.
const MAX_INITS_IGNORED: u32 = 3;

/// Handshake inits answered (each costing four DHs) per second, across
/// all peers, and the burst allowed above that. Peers send an init at
/// most every [`Timers::retry_initial`] while down, so this is far more
/// than any LAN's worth of peers needs, and it bounds what replaying
/// captured inits (whose MACs are genuine) can cost.
const INIT_RATE: f64 = 20.0;
const INIT_BURST: f64 = 20.0;

/// How long a session replaced by a rekey keeps receiving after the first
/// datagram arrives on its successor, for datagrams the peer sent on the
/// old one just before switching that arrive late.
const REKEY_GRACE: Duration = Duration::from_millis(500);

/// A source sending another protocol version is warned about at most this
/// often...
const VERSION_WARN_EVERY: Duration = Duration::from_secs(3600);
/// ...with at most one such warning (from any source) per this long...
const VERSION_WARN_GAP: Duration = Duration::from_secs(1);
/// ...and this many sources remembered.
const VERSION_WARN_SOURCES: usize = 64;

/// A change to the peers, carried out on the driver thread.
pub(super) enum Command {
    Add {
        id: PeerId,
        spec: PeerSpec,
        peer: Arc<SharedPeer>,
        reply: SyncSender<Result<(), PeerError>>,
    },
    Remove {
        id: PeerId,
        reply: SyncSender<Result<(), PeerError>>,
    },
    Update {
        id: PeerId,
        name: Arc<str>,
        reply: SyncSender<Result<(), PeerError>>,
    },
}

pub(super) struct Driver<F> {
    handle: Handle,
    key: PrivateKey,
    public_key: PublicKey,
    timers: Timers,
    /// Indexed by [`PeerId`]; `None` once removed.
    peers: Vec<Option<PeerState>>,
    commands: Receiver<Command>,
    handler: F,
    init_tokens: TokenBucket,
    version_warnings: VersionWarnings,
}

struct PeerState {
    name: Arc<str>,
    /// The peer's public key and init MAC key.
    key: PeerKey,
    /// What senders see of this peer.
    shared: Arc<SharedPeer>,
    /// The established session, if the peer is up.
    current: Option<Live>,
    /// The session a rekey replaced, still receiving until it expires.
    previous: Option<Replaced>,
    /// A session this side created by answering an init, waiting for the
    /// peer's first datagram on it to confirm the handshake completed.
    unconfirmed: Option<Unconfirmed>,
    /// This side's outstanding handshake init.
    pending: Option<Pending>,
    /// When to next (re)send an init (while down, or rekeying).
    retry_at: Instant,
    retry_delay: Duration,
    /// The newest init timestamp accepted from this peer.
    newest_init: Option<Timestamp>,
    /// The last init answered and the response sent, for answering its
    /// retransmissions.
    answered: Option<Box<([u8; INIT_LEN], [u8; RESPONSE_LEN])>>,
    /// Where the peer last sent from: the source of its handshake, or of
    /// its newest authenticated datagram since.
    seen_at: Option<SocketAddr>,
    /// Inits from this peer ignored in favor of our pending one.
    inits_ignored: u32,
}

impl PeerState {
    fn new(
        local: &PrivateKey,
        spec: &PeerSpec,
        shared: Arc<SharedPeer>,
        timers: Timers,
        now: Instant,
    ) -> Self {
        Self {
            name: spec.name.as_str().into(),
            key: PeerKey::new(local, spec.public_key),
            shared,
            current: None,
            previous: None,
            unconfirmed: None,
            pending: None,
            retry_at: now,
            retry_delay: timers.retry_initial,
            newest_init: None,
            answered: None,
            seen_at: None,
            inits_ignored: 0,
        }
    }
}

struct Live {
    session: Arc<Session>,
    last_received: Instant,
    /// When the session was established, for rekeying.
    established: Instant,
}

struct Replaced {
    session: Arc<Session>,
    expires: Instant,
    /// Whether the peer has been heard on the newer session since. If so,
    /// it has stopped sending on this one: anything still arriving on it
    /// is a straggler, whose source says nothing about where the peer is.
    superseded: bool,
}

struct Unconfirmed {
    session: Arc<Session>,
    created: Instant,
    /// For a rekey, this side's index for the session it replaces.
    replaces: Option<u32>,
}

struct Pending {
    initiation: Initiation,
    created: Instant,
    /// For a rekey, the session it replaces.
    replaces: Option<Arc<Session>>,
}

impl<F> Driver<F>
where
    F: FnMut(&Handle, Event<'_>),
{
    pub(super) fn new(
        handle: Handle,
        config: EndpointConfig,
        shared: Vec<Arc<SharedPeer>>,
        commands: Receiver<Command>,
        handler: F,
    ) -> Self {
        let now = Instant::now();
        let peers = config
            .peers
            .into_iter()
            .zip(shared)
            .map(|(spec, shared)| {
                Some(PeerState::new(
                    &config.private_key,
                    &spec,
                    shared,
                    config.timers,
                    now,
                ))
            })
            .collect();
        Self {
            handle,
            public_key: config.private_key.public_key(),
            key: config.private_key,
            timers: config.timers,
            peers,
            commands,
            handler,
            init_tokens: TokenBucket::new(now),
            version_warnings: VersionWarnings::default(),
        }
    }

    /// Every current peer, with its index.
    fn live(&self) -> impl Iterator<Item = (usize, &PeerState)> {
        self.peers
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|s| (i, s)))
    }

    fn state(&self, index: usize) -> Option<&PeerState> {
        self.peers.get(index)?.as_ref()
    }

    fn state_mut(&mut self, index: usize) -> Option<&mut PeerState> {
        self.peers.get_mut(index)?.as_mut()
    }

    fn on_commands(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            match command {
                Command::Add {
                    id,
                    spec,
                    peer,
                    reply,
                } => {
                    let result = if self
                        .live()
                        .any(|(_, s)| *s.key.public_key() == spec.public_key)
                        || spec.public_key == self.public_key
                    {
                        Err(PeerError::DuplicateKey)
                    } else if self.peers.get(id.index()).is_some_and(Option::is_some) {
                        Err(PeerError::TooMany)
                    } else {
                        self.add(id, &spec, peer);
                        Ok(())
                    };
                    let _ = reply.send(result);
                }
                Command::Remove { id, reply } => {
                    let result = if self.state(id.index()).is_some() {
                        self.remove(id.index());
                        Ok(())
                    } else {
                        Err(PeerError::NoSuchPeer)
                    };
                    let _ = reply.send(result);
                }
                Command::Update { id, name, reply } => {
                    let now = Instant::now();
                    let retry_initial = self.timers.retry_initial;
                    let result = match self.state_mut(id.index()) {
                        Some(state) => {
                            if *state.name != *name {
                                info!(peer = %state.name, new_name = %name, "peer renamed");
                            }
                            state.name = name;
                            // A new address may be reachable where the old
                            // one wasn't: try it now.
                            if state.current.is_none() {
                                state.retry_at = now;
                                state.retry_delay = retry_initial;
                            }
                            Ok(())
                        }
                        None => Err(PeerError::NoSuchPeer),
                    };
                    let _ = reply.send(result);
                }
            }
        }
    }

    fn add(&mut self, id: PeerId, spec: &PeerSpec, peer: Arc<SharedPeer>) {
        let index = id.index();
        {
            let mut shared = self
                .handle
                .shared
                .peers
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if shared.len() <= index {
                shared.resize(index + 1, None);
            }
            shared[index] = Some(Arc::clone(&peer));
        }
        if self.peers.len() <= index {
            self.peers.resize_with(index + 1, || None);
        }
        self.peers[index] = Some(PeerState::new(
            &self.key,
            spec,
            peer,
            self.timers,
            Instant::now(),
        ));
        info!(peer = spec.name, address = %spec.address, "peer added");
    }

    fn remove(&mut self, index: usize) {
        self.go_down(index, Instant::now());
        let Some(state) = self.peers.get_mut(index).and_then(Option::take) else {
            return;
        };
        if let Some(slot) = self
            .handle
            .shared
            .peers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(index)
        {
            *slot = None;
        }
        state.shared.up.store(false, Ordering::Relaxed);
        *lock(&state.shared.route) = super::Route::default();
        info!(peer = %state.name, "peer removed");
    }

    pub(super) fn run(mut self) {
        // One spare byte, so an oversized datagram is seen as such rather
        // than silently truncated to a valid length.
        let mut buf = [0; MAX_DATAGRAM + 1];
        let mut plaintext = [0; MAX_PAYLOAD];
        let mut timeout = None;

        loop {
            if self.handle.shared.stopped.load(Ordering::SeqCst) {
                return;
            }
            self.on_commands();
            let now = Instant::now();
            self.on_timers(now);

            let wait = quantize(
                self.next_deadline(now)
                    .saturating_duration_since(Instant::now()),
            );
            let socket = &self.handle.shared.socket;
            if timeout != Some(wait) {
                if let Err(e) = socket.set_read_timeout(Some(wait)) {
                    warn!("setting transport socket timeout: {e}");
                }
                timeout = Some(wait);
            }

            match socket.recv_from(&mut buf) {
                Ok((len, src)) => self.on_datagram(&buf[..len], canonical(src), &mut plaintext),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => {
                    // e.g. a queued ICMP error; nothing to do but go on.
                    debug!("transport socket receive: {e}");
                }
            }
        }
    }

    fn next_deadline(&self, now: Instant) -> Instant {
        let epoch = self.handle.shared.epoch;
        let mut deadline = now + MAX_WAIT;
        for (_, state) in self.live() {
            if let Some(live) = &state.current {
                let last_sent = state.shared.last_sent(epoch);
                deadline = deadline
                    .min(live.last_received + self.timers.dead_after)
                    .min(last_sent + self.timers.keepalive);
                if live.session.is_initiator() {
                    deadline = deadline.min(
                        state
                            .retry_at
                            .max(live.established + self.timers.rekey_after),
                    );
                }
            } else {
                deadline = deadline.min(state.retry_at);
            }
            if let Some(unconfirmed) = &state.unconfirmed {
                deadline = deadline.min(unconfirmed.created + self.timers.dead_after);
            }
            if let Some(replaced) = &state.previous {
                deadline = deadline.min(replaced.expires);
            }
        }
        deadline
    }

    fn on_timers(&mut self, now: Instant) {
        for index in 0..self.peers.len() {
            let Some(state) = self.peers[index].as_mut() else {
                continue;
            };
            if state
                .unconfirmed
                .as_ref()
                .is_some_and(|u| now >= u.created + self.timers.dead_after)
            {
                debug!(peer = %state.name, "unconfirmed session expired");
                state.unconfirmed = None;
            }
            if state
                .previous
                .as_ref()
                .is_some_and(|replaced| now >= replaced.expires)
            {
                trace!(peer = %state.name, "replaced session expired");
                state.previous = None;
            }

            if let Some(live) = &state.current {
                if now >= live.last_received + self.timers.dead_after {
                    info!(peer = %state.name, "peer stopped responding");
                    self.go_down(index, now);
                    self.send_init(index, now);
                    continue;
                }
                let last_sent = state.shared.last_sent(self.handle.shared.epoch);
                let rekey = live.session.is_initiator()
                    && now >= live.established + self.timers.rekey_after
                    && now >= state.retry_at;
                if now >= last_sent + self.timers.keepalive {
                    self.send_keepalive(index);
                }
                if rekey {
                    self.send_init(index, now);
                }
            } else if now >= state.retry_at {
                self.send_init(index, now);
            }
        }
    }

    fn on_datagram(&mut self, datagram: &[u8], src: SocketAddr, plaintext: &mut [u8]) {
        let now = Instant::now();
        match classify(datagram) {
            Ok(Datagram::Init) => self.on_init(datagram, src, now),
            Ok(Datagram::Response { receiver_index }) => {
                self.on_response(datagram, receiver_index, src, now);
            }
            Ok(Datagram::Data { receiver_index, .. }) => {
                self.on_data(datagram, receiver_index, src, now, plaintext);
            }
            Err(Error::Version(version)) => {
                if self.version_warnings.should_warn(src, now) {
                    warn!(
                        %src,
                        "dropped a datagram of transport protocol version {version}; this nioxd \
                         speaks {PROTOCOL_VERSION} (is the peer running another niox version?)"
                    );
                } else {
                    trace!(%src, "dropped datagram of protocol version {version}");
                }
            }
            Err(e) => trace!(%src, "dropped datagram: {e}"),
        }
    }

    fn on_init(&mut self, init: &[u8], src: SocketAddr, now: Instant) {
        // A retransmission of an init already answered: resend the answer.
        // (respond() would reject it as a replay.)
        if let Some((_, state)) = self
            .live()
            .find(|(_, s)| s.answered.as_ref().is_some_and(|a| a.0 == init))
        {
            if let Some(answered) = &state.answered {
                trace!(peer = %state.name, %src, "resending handshake response");
                let response = answered.1;
                let _ = self.handle.shared.send_to(&response, src);
            }
            return;
        }

        // The MAC names the peer, without any DH. Only then is the init
        // worth decrypting, and only within the rate limit.
        let Some(index) = self
            .live()
            .find_map(|(i, s)| s.key.init_mac_matches(init).then_some(i))
        else {
            trace!(%src, "dropped handshake init from no configured peer");
            return;
        };
        if !self.init_tokens.take(now) {
            trace!(%src, "dropped handshake init over the rate limit");
            return;
        }
        let local_index = self.new_index();
        let Some(state) = self.state(index) else {
            return;
        };
        let current = state.current.as_ref().map(|l| l.session.local_index());
        match respond(
            &self.key,
            &state.key,
            init,
            local_index,
            state.newest_init,
            current,
        ) {
            Ok(responded) => self.on_init_accepted(index, init, responded, src, now),
            Err(e) => debug!(peer = %state.name, %src, "dropped handshake init: {e}"),
        }
    }

    fn on_init_accepted(
        &mut self,
        index: usize,
        init: &[u8],
        responded: Responded,
        src: SocketAddr,
        now: Instant,
    ) {
        let public_key = self.public_key;
        let shared = Arc::clone(&self.handle.shared);
        let Some(state) = self.state_mut(index) else {
            return;
        };
        let we_initiate = public_key.as_bytes() < state.key.public_key().as_bytes();

        // Both sides initiating at once: the lower public key's init wins.
        // Nudge the peer with ours right away instead of waiting out the
        // retry delay. Only hold out for a few rounds, though: if the peer
        // keeps initiating, our init isn't getting through (say it rejects
        // the timestamp because our clock stepped back), and answering
        // theirs is the only way up.
        if we_initiate
            && let Some(pending) = &state.pending
            && state.inits_ignored < MAX_INITS_IGNORED
        {
            state.inits_ignored += 1;
            debug!(peer = %state.name, "simultaneous handshake; keeping ours");
            let _ = shared.send_to(pending.initiation.datagram(), src);
            return;
        }

        let replaces = if responded.session.continues() {
            debug!(peer = %state.name, %src, "answering rekey");
            state.current.as_ref().map(|l| l.session.local_index())
        } else {
            debug!(peer = %state.name, %src, "answering handshake");
            None
        };
        state.newest_init = Some(responded.timestamp);
        let mut init_bytes = [0; INIT_LEN];
        init_bytes.copy_from_slice(init);
        state.answered = Some(Box::new((init_bytes, responded.datagram)));
        state.unconfirmed = Some(Unconfirmed {
            session: Arc::new(responded.session),
            created: now,
            replaces,
        });
        state.inits_ignored = 0;
        // While down, keep our own handshake going too, and take whichever
        // completes first: the init just answered may be a replay (any
        // recorded one passes once this side has restarted), which never
        // confirms. While up, the peer drives this handshake (a rekey, or
        // the peer restarting), and an own rekey in flight is moot.
        if state.current.is_some() {
            state.pending = None;
        }
        if let Err(e) = shared.send_to(&responded.datagram, src) {
            debug!(peer = %state.name, %src, "sending handshake response: {e}");
        }
    }

    fn on_response(&mut self, response: &[u8], receiver_index: u32, src: SocketAddr, now: Instant) {
        let Some(index) = self.live().find_map(|(i, s)| {
            s.pending
                .as_ref()
                .is_some_and(|p| p.initiation.local_index() == receiver_index)
                .then_some(i)
        }) else {
            trace!(%src, "dropped handshake response for no pending handshake");
            return;
        };
        let Some(state) = self.state_mut(index) else {
            return;
        };
        let Some(pending) = &mut state.pending else {
            return;
        };
        match pending.initiation.complete(response) {
            Ok(session) => {
                let continues = session.continues()
                    && matches!(
                        (&pending.replaces, &state.current),
                        (Some(old), Some(live)) if Arc::ptr_eq(old, &live.session)
                    );
                state.seen_at = Some(src);
                self.establish(index, Arc::new(session), continues, now);
                // Confirm the session to the responder right away.
                self.send_keepalive(index);
            }
            Err(e) => debug!(peer = %state.name, %src, "dropped handshake response: {e}"),
        }
    }

    fn on_data(
        &mut self,
        datagram: &[u8],
        receiver_index: u32,
        src: SocketAddr,
        now: Instant,
        plaintext: &mut [u8],
    ) {
        let found = self.live().find_map(|(index, s)| {
            if let Some(live) = &s.current
                && live.session.local_index() == receiver_index
            {
                return Some((index, Arc::clone(&live.session), Via::Current));
            }
            if let Some(replaced) = &s.previous
                && replaced.session.local_index() == receiver_index
            {
                return Some((index, Arc::clone(&replaced.session), Via::Previous));
            }
            match &s.unconfirmed {
                Some(u) if u.session.local_index() == receiver_index => {
                    Some((index, Arc::clone(&u.session), Via::Unconfirmed))
                }
                _ => None,
            }
        });
        let Some((index, session, via)) = found else {
            trace!(%src, "dropped data for unknown session index {receiver_index:#010x}");
            return;
        };

        let Opened { payload, newest } = match session.open(datagram, plaintext) {
            Ok(opened) => opened,
            Err(e) => {
                if let Some(state) = self.state(index) {
                    trace!(peer = %state.name, %src, "dropped data: {e}");
                }
                return;
            }
        };

        if via == Via::Unconfirmed
            && let Some(state) = self.state_mut(index)
            && let Some(unconfirmed) = state.unconfirmed.take()
        {
            let continues = matches!(
                (unconfirmed.replaces, &state.current),
                (Some(old), Some(live)) if live.session.local_index() == old
            );
            state.seen_at = Some(src);
            self.establish(index, session, continues, now);
        }
        let Some(state) = self.state_mut(index) else {
            return;
        };
        if let Some(live) = &mut state.current {
            live.last_received = now;
        }
        // The peer has switched to the new session: the old one need only
        // catch stragglers now.
        if via != Via::Previous
            && let Some(replaced) = &mut state.previous
        {
            replaced.expires = replaced.expires.min(now + REKEY_GRACE);
            replaced.superseded = true;
        }
        // Follow the peer only to where it sent from last. A datagram that
        // arrives behind a newer one (or on a session the peer has moved
        // off) may have been captured and resent from elsewhere: following
        // it would send replies there until the peer's next datagram.
        let latest = newest
            && !(via == Via::Previous && state.previous.as_ref().is_some_and(|r| r.superseded));
        if latest && state.seen_at != Some(src) {
            info!(peer = %state.name, %src, "peer moved to a new address");
            state.seen_at = Some(src);
            lock(&state.shared.route).addr = Some(src);
        }

        if let Payload::Data(subsystem, body) = payload {
            (self.handler)(
                &self.handle,
                Event::Data {
                    peer: PeerId::new(index),
                    subsystem,
                    body,
                },
            );
        }
    }

    /// Makes `session` the peer's current one. A rekey (`continues`, and
    /// the peer is up) swaps it in silently, keeping the old session to
    /// receive what the peer sent on it before switching. Otherwise the
    /// peer is reported up (after reporting the old session down, if there
    /// was one), since whatever it knew about this side is gone.
    fn establish(&mut self, index: usize, session: Arc<Session>, continues: bool, now: Instant) {
        let Some(state) = self.state(index) else {
            return;
        };
        let rekey = continues && state.current.is_some();
        if state.current.is_some() && !rekey {
            info!(peer = %state.name, "peer re-handshook");
            self.go_down(index, now);
        }
        let (retry_initial, dead_after) = (self.timers.retry_initial, self.timers.dead_after);
        let Some(state) = self.state_mut(index) else {
            return;
        };
        // Whichever handshake completed first wins; the other is moot.
        state.pending = None;
        state.unconfirmed = None;
        state.inits_ignored = 0;
        state.retry_delay = retry_initial;
        state.retry_at = now;
        let shared = &state.shared;
        {
            let mut route = lock(&shared.route);
            route.session = Some(Arc::clone(&session));
            route.addr = state.seen_at.or(*lock(&shared.configured));
        }
        let old = state.current.replace(Live {
            session,
            last_received: now,
            established: now,
        });
        if rekey {
            // Until the peer is heard on the new session, it may still be
            // sending on the old one, for as long as it stays alive.
            state.previous = old.map(|old| Replaced {
                session: old.session,
                expires: now + dead_after,
                superseded: false,
            });
            debug!(peer = %state.name, "rekeyed");
            return;
        }
        shared.up.store(true, Ordering::Relaxed);
        info!(peer = %state.name, addr = ?state.seen_at, "peer up");
        (self.handler)(&self.handle, Event::Up(PeerId::new(index)));
    }

    fn go_down(&mut self, index: usize, now: Instant) {
        let retry_initial = self.timers.retry_initial;
        let Some(state) = self.state_mut(index) else {
            return;
        };
        if state.current.take().is_none() {
            return;
        }
        state.previous = None;
        state.pending = None;
        state.retry_delay = retry_initial;
        state.retry_at = now;
        state.shared.up.store(false, Ordering::Relaxed);
        lock(&state.shared.route).session = None;
        info!(peer = %state.name, "peer down");
        (self.handler)(&self.handle, Event::Down(PeerId::new(index)));
    }

    fn send_keepalive(&self, index: usize) {
        let Some(state) = self.state(index) else {
            return;
        };
        let shared = &self.handle.shared;
        if let Err(e) = shared.seal_and_send_to(&state.shared, Payload::Keepalive) {
            debug!(peer = %state.name, "sending keepalive: {e:#}");
            // Count the attempt anyway, or the keepalive deadline stays in
            // the past and this retries every millisecond while the
            // network is down.
            state
                .shared
                .last_sent
                .store(shared.nanos_since_epoch(), Ordering::Relaxed);
        }
    }

    /// Sends (or retransmits) this side's init, and schedules the next
    /// retry.
    fn send_init(&mut self, index: usize, now: Instant) {
        let Some(state) = self.state(index) else {
            return;
        };
        let stale = state
            .pending
            .as_ref()
            .is_none_or(|p| now >= p.created + self.timers.init_lifetime);
        if stale {
            let local_index = self.new_index();
            let key = self.key.clone();
            let Some(state) = self.state_mut(index) else {
                return;
            };
            // While up, this is a rekey of the current session.
            let replaces = state.current.as_ref().map(|l| Arc::clone(&l.session));
            let named = replaces.as_ref().map(|s| s.remote_index());
            match initiate(&key, &state.key, local_index, Timestamp::now(), named) {
                Ok(initiation) => {
                    state.pending = Some(Pending {
                        initiation,
                        created: now,
                        replaces,
                    });
                }
                Err(e) => warn!(peer = %state.name, "starting handshake: {e}"),
            }
        }

        let (retry_max, shared) = (self.timers.retry_max, Arc::clone(&self.handle.shared));
        let Some(state) = self.state_mut(index) else {
            return;
        };
        let configured = *lock(&state.shared.configured);
        if let Some(pending) = &state.pending {
            let mut targets = [configured, state.seen_at];
            if targets[0] == targets[1] {
                targets[1] = None;
            }
            for addr in targets.into_iter().flatten() {
                trace!(peer = %state.name, %addr, "sending handshake init");
                if let Err(e) = shared.send_to(pending.initiation.datagram(), addr) {
                    debug!(peer = %state.name, %addr, "sending handshake init: {e}");
                }
            }
        }

        state.retry_at = now + jitter(state.retry_delay);
        state.retry_delay = (state.retry_delay * 2).min(retry_max);
    }

    /// A random nonzero session index (an init names no replaced session
    /// with 0) not used by any current, previous, unconfirmed, or pending
    /// session.
    fn new_index(&self) -> u32 {
        loop {
            let index = random_u32();
            let in_use = index == 0
                || self.live().any(|(_, s)| {
                    s.current
                        .as_ref()
                        .is_some_and(|l| l.session.local_index() == index)
                        || s.previous
                            .as_ref()
                            .is_some_and(|r| r.session.local_index() == index)
                        || s.unconfirmed
                            .as_ref()
                            .is_some_and(|u| u.session.local_index() == index)
                        || s.pending
                            .as_ref()
                            .is_some_and(|p| p.initiation.local_index() == index)
                });
            if !in_use {
                return index;
            }
        }
    }
}

/// Which of a peer's sessions a data datagram arrived on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Via {
    Current,
    Previous,
    Unconfirmed,
}

/// A token bucket for answering handshake inits: [`INIT_RATE`] a second,
/// bursting to [`INIT_BURST`].
struct TokenBucket {
    tokens: f64,
    updated: Instant,
}

impl TokenBucket {
    fn new(now: Instant) -> Self {
        Self {
            tokens: INIT_BURST,
            updated: now,
        }
    }

    /// Takes a token if there is one.
    fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens = (self.tokens + elapsed * INIT_RATE).min(INIT_BURST);
        self.updated = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Which sources were last warned about sending another protocol version,
/// and when, so a peer on an older niox is logged without a flood of
/// (possibly spoofed) datagrams flooding the log.
#[derive(Default)]
struct VersionWarnings {
    by_source: HashMap<SocketAddr, Instant>,
    last: Option<Instant>,
}

impl VersionWarnings {
    fn should_warn(&mut self, src: SocketAddr, now: Instant) -> bool {
        let recent = |at: &Instant| now.saturating_duration_since(*at) < VERSION_WARN_EVERY;
        if self.by_source.get(&src).is_some_and(recent)
            || self
                .last
                .is_some_and(|at| now.saturating_duration_since(at) < VERSION_WARN_GAP)
        {
            return false;
        }
        if self.by_source.len() >= VERSION_WARN_SOURCES {
            self.by_source.retain(|_, at| recent(at));
            if self.by_source.len() >= VERSION_WARN_SOURCES
                && let Some(oldest) = self
                    .by_source
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(src, _)| *src)
            {
                self.by_source.remove(&oldest);
            }
        }
        self.by_source.insert(src, now);
        self.last = Some(now);
        true
    }
}

/// Rounds a receive timeout down to a power of two milliseconds, clamped
/// to 1ms..=[`MAX_WAIT`].
///
/// The time to the next deadline shrinks continuously, so with the exact
/// value the socket timeout would be reset (a syscall) before nearly every
/// datagram on a busy receive path. Rounded down this way it changes only
/// about ten times per deadline, at the cost of waking a little early,
/// which the loop absorbs by computing the remaining wait again.
fn quantize(wait: Duration) -> Duration {
    let max = u64::try_from(MAX_WAIT.as_millis()).unwrap_or(u64::MAX);
    let ms = u64::try_from(wait.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(1, max);
    let pow = 1u64 << ms.ilog2();
    Duration::from_millis(if ms == max { max } else { pow })
}

/// Up to 25% extra, so two peers that went down together don't retry in
/// lockstep.
fn jitter(delay: Duration) -> Duration {
    delay + delay.mul_f64(f64::from(random_u32() % 1024) / 4096.0)
}

fn random_u32() -> u32 {
    // The OS random source doesn't fail on any supported platform. If it
    // somehow did, the counter still yields distinct (if predictable)
    // values, so index allocation always terminates.
    static FALLBACK: AtomicU32 = AtomicU32::new(0);
    let mut bytes = [0; 4];
    let _ = getrandom::fill(&mut bytes);
    u32::from_ne_bytes(bytes) ^ FALLBACK.fetch_add(0x9E37_79B9, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_rate_limit() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(start);
        let burst = (0..100).filter(|_| bucket.take(start)).count();
        assert_eq!(burst as f64, INIT_BURST);
        // Refills at INIT_RATE, never past the burst.
        let later = start + Duration::from_millis(500);
        let refilled = (0..100).filter(|_| bucket.take(later)).count();
        assert_eq!(refilled as f64, INIT_RATE / 2.0);
        let much_later = later + Duration::from_secs(3600);
        let capped = (0..100).filter(|_| bucket.take(much_later)).count();
        assert_eq!(capped as f64, INIT_BURST);
    }

    #[test]
    fn version_warnings_are_rate_limited() {
        let src = |port| SocketAddr::from(([192, 0, 2, 1], port));
        let start = Instant::now();
        let mut warnings = VersionWarnings::default();
        assert!(warnings.should_warn(src(1), start));
        // Not again for the same source, nor for another within the gap.
        assert!(!warnings.should_warn(src(1), start + VERSION_WARN_GAP));
        assert!(!warnings.should_warn(src(2), start));
        assert!(warnings.should_warn(src(2), start + VERSION_WARN_GAP));
        // The first source again once its interval is up.
        assert!(warnings.should_warn(src(1), start + VERSION_WARN_EVERY));

        // Many sources: the table stays bounded, and each new one is still
        // warned about (one per gap).
        let mut at = start + VERSION_WARN_EVERY;
        for port in 100..300 {
            at += VERSION_WARN_GAP;
            assert!(warnings.should_warn(src(port), at));
            assert!(warnings.by_source.len() <= VERSION_WARN_SOURCES);
        }
    }

    #[test]
    fn timeouts_round_down_to_powers_of_two() {
        let ms = Duration::from_millis;
        assert_eq!(quantize(Duration::ZERO), ms(1));
        assert_eq!(quantize(Duration::from_micros(900)), ms(1));
        assert_eq!(quantize(ms(3)), ms(2));
        assert_eq!(quantize(ms(999)), ms(512));
        assert_eq!(quantize(MAX_WAIT), MAX_WAIT);
        assert_eq!(quantize(Duration::from_secs(60)), MAX_WAIT);
        // A shrinking wait changes the timeout only at powers of two.
        let distinct: std::collections::BTreeSet<_> = (1..=999).map(|m| quantize(ms(m))).collect();
        assert_eq!(distinct.len(), 10);
    }
}
