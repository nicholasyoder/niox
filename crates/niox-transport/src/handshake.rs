//! The Noise KK handshake: [`initiate`], [`respond`], and
//! [`Initiation::complete`].

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use blake2::digest::{KeyInit, Mac as _};
use blake2::{Blake2s256, Blake2sMac, Digest as _};
use niox_config::{PrivateKey, PublicKey};
use snow::{Builder, HandshakeState};

use crate::Error;
use crate::packet::{
    self, Datagram, INDEX_LEN, INIT_LEN, INIT_PAYLOAD_LEN, MAC_LEN, PREFIX_LEN, RESPONSE_LEN,
    RESPONSE_PAYLOAD_LEN, TIMESTAMP_LEN, TYPE_INIT, TYPE_RESPONSE,
};
use crate::session::Session;

/// Curve25519 for DH, ChaCha20-Poly1305 (fast without AES hardware, e.g.
/// on a Raspberry Pi host), and BLAKE2s, as in WireGuard.
const PATTERN: &str = "Noise_KK_25519_ChaChaPoly_BLAKE2s";

/// Mixed into every handshake hash, so a peer speaking a different
/// protocol version fails the handshake instead of misreading it.
const PROLOGUE: &[u8] = b"niox transport v4";

/// Hashed with the static-static DH into a [`PeerKey`]'s MAC key.
const MAC_LABEL: &[u8] = b"niox mac";

/// The bytes of an init its MAC covers: everything before it.
const MAC_COVERS: usize = INIT_LEN - MAC_LEN;

type InitMac = Blake2sMac<blake2::digest::consts::U16>;

/// A configured peer's public key, with the key this machine and that
/// peer MAC their handshake inits with.
///
/// The MAC key is `BLAKE2s("niox mac" || DH(s_local, s_peer))`, so only
/// the two peers can compute it (the same on both sides), and a valid MAC
/// names which peer an init is from. Checking it costs a keyed hash,
/// where trying an init against a peer's key costs two DHs, so a receiver
/// can turn away forged inits cheaply, as WireGuard's `mac1` lets it.
/// The DH happens once, in [`PeerKey::new`], when the peer is added.
#[derive(Clone)]
pub struct PeerKey {
    public_key: PublicKey,
    mac_key: [u8; 32],
}

impl fmt::Debug for PeerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PeerKey")
            .field("public_key", &self.public_key)
            .finish_non_exhaustive()
    }
}

impl PeerKey {
    pub fn new(local: &PrivateKey, peer: PublicKey) -> Self {
        let mut dh = local.diffie_hellman(&peer);
        let mac_key = Blake2s256::new()
            .chain_update(MAC_LABEL)
            .chain_update(dh)
            .finalize()
            .into();
        dh.fill(0);
        Self {
            public_key: peer,
            mac_key,
        }
    }

    pub fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    fn mac(&self) -> InitMac {
        <InitMac as KeyInit>::new(&self.mac_key.into())
    }

    /// Whether `init`, a datagram [`classify`](crate::classify) reported
    /// as an init, carries this peer pair's MAC. No DH: this is the cheap
    /// check that comes before [`respond`]. The comparison is constant
    /// time.
    pub fn init_mac_matches(&self, init: &[u8]) -> bool {
        if init.len() != INIT_LEN {
            return false;
        }
        let mut mac = self.mac();
        mac.update(&init[..MAC_COVERS]);
        mac.verify_slice(&init[MAC_COVERS..]).is_ok()
    }

    fn write_init_mac(&self, init: &mut [u8; INIT_LEN]) {
        let mut mac = self.mac();
        mac.update(&init[..MAC_COVERS]);
        init[MAC_COVERS..].copy_from_slice(&mac.finalize().into_bytes());
    }
}

impl Drop for PeerKey {
    fn drop(&mut self) {
        self.mac_key.fill(0);
    }
}

/// When a handshake init was created: nanoseconds since the Unix epoch.
///
/// A responder only accepts an init newer than the last one it accepted
/// from the same peer, so a recorded init can't be replayed later. This
/// relies on the initiator's wall clock not stepping backwards across a
/// restart; if it does, its handshakes are refused until the clock passes
/// the old value again (the same tradeoff WireGuard makes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(u64);

impl Timestamp {
    /// The current time, strictly greater than any earlier `now()` in this
    /// process, so two inits created in quick succession never tie.
    pub fn now() -> Self {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        let mut last = LAST.load(Ordering::Relaxed);
        loop {
            let next = wall.max(last.saturating_add(1));
            match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Self(next),
                Err(actual) => last = actual,
            }
        }
    }

    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    pub const fn as_nanos(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
thread_local! {
    /// Handshake states built on this thread. Every DH a handshake does
    /// happens inside one, so a test can tell whether a call did any.
    static STATES_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn builder<'a>(local: &'a PrivateKey, peer: &'a PublicKey) -> Result<Builder<'a>, Error> {
    #[cfg(test)]
    STATES_BUILT.with(|n| n.set(n.get() + 1));
    let params = PATTERN.parse()?;
    Ok(Builder::new(params)
        .local_private_key(local.as_bytes())?
        .remote_public_key(peer.as_bytes())?
        .prologue(PROLOGUE)?)
}

/// A handshake this side started, waiting for the peer's response.
pub struct Initiation {
    /// `None` once the handshake has completed.
    state: Option<HandshakeState>,
    local_index: u32,
    datagram: [u8; INIT_LEN],
}

impl fmt::Debug for Initiation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Initiation")
            .field("local_index", &self.local_index)
            .field("complete", &self.state.is_none())
            .finish_non_exhaustive()
    }
}

/// Starts a handshake with `peer`, MACing the init with its [`PeerKey`].
///
/// `local_index` is how the peer will address the resulting session (and
/// the response to this init); the caller picks one not already in use.
/// `timestamp` is normally [`Timestamp::now`].
///
/// `replaces` is, for a rekey, the peer's index for the session this one
/// is to replace ([`Session::remote_index`]); `None` (or 0) for a fresh
/// handshake. If the peer still has that session, it says so in its
/// response, and the new session [`continues`](Session::continues) it.
///
/// To retransmit, resend [`Initiation::datagram`] unchanged. Calling
/// `initiate` again starts a separate handshake with a new ephemeral key.
pub fn initiate(
    local: &PrivateKey,
    peer: &PeerKey,
    local_index: u32,
    timestamp: Timestamp,
    replaces: Option<u32>,
) -> Result<Initiation, Error> {
    let mut state = builder(local, &peer.public_key)?.build_initiator()?;

    let mut payload = [0; INIT_PAYLOAD_LEN];
    payload[..INDEX_LEN].copy_from_slice(&local_index.to_be_bytes());
    payload[INDEX_LEN..INDEX_LEN + TIMESTAMP_LEN].copy_from_slice(&timestamp.0.to_be_bytes());
    payload[INDEX_LEN + TIMESTAMP_LEN..].copy_from_slice(&replaces.unwrap_or(0).to_be_bytes());

    let mut datagram = [0; INIT_LEN];
    packet::write_prefix(&mut datagram, TYPE_INIT);
    let written = state.write_message(&payload, &mut datagram[PREFIX_LEN..MAC_COVERS])?;
    debug_assert_eq!(PREFIX_LEN + written, MAC_COVERS);
    peer.write_init_mac(&mut datagram);

    Ok(Initiation {
        state: Some(state),
        local_index,
        datagram,
    })
}

impl Initiation {
    /// The init datagram to send to the peer.
    pub fn datagram(&self) -> &[u8] {
        &self.datagram
    }

    pub fn local_index(&self) -> u32 {
        self.local_index
    }

    /// Finishes the handshake with the peer's response.
    ///
    /// A response that fails to verify leaves the initiation untouched, so
    /// a forged or corrupted datagram can't spoil the real response still
    /// on its way. After success, further calls return
    /// [`Error::AlreadyComplete`].
    pub fn complete(&mut self, response: &[u8]) -> Result<Session, Error> {
        let Datagram::Response { receiver_index } = packet::classify(response)? else {
            return Err(Error::UnexpectedType {
                expected: "handshake response",
            });
        };
        if receiver_index != self.local_index {
            return Err(Error::WrongIndex {
                expected: self.local_index,
                got: receiver_index,
            });
        }
        let state = self.state.as_mut().ok_or(Error::AlreadyComplete)?;

        let mut payload = [0; RESPONSE_PAYLOAD_LEN];
        let read = state.read_message(&response[PREFIX_LEN + INDEX_LEN..], &mut payload)?;
        if read != RESPONSE_PAYLOAD_LEN {
            return Err(Error::Malformed("wrong handshake response payload length"));
        }
        let remote_index = packet::read_u32(&payload);
        let continues = match payload[INDEX_LEN] {
            0 => false,
            1 => true,
            _ => return Err(Error::Malformed("bad handshake response flag")),
        };

        let state = self.state.take().ok_or(Error::AlreadyComplete)?;
        Session::new(state, self.local_index, remote_index, continues)
    }
}

/// The responder's side of a completed handshake.
#[derive(Debug)]
pub struct Responded {
    /// The response datagram to send back to the initiator.
    pub datagram: [u8; RESPONSE_LEN],
    pub session: Session,
    /// The init's timestamp. Once the caller commits to this session, it
    /// passes this as `newest_seen` the next time it responds to the same
    /// peer.
    pub timestamp: Timestamp,
}

/// Answers a handshake `init` that claims to come from `peer`.
///
/// `newest_seen` is the timestamp of the last init accepted from `peer`
/// (`None` if there wasn't one); an init that isn't newer is rejected as a
/// replay. `current` is this side's index for its current session with
/// `peer`, if any: an init that names it as the session it replaces is a
/// rekey, and the response tells the initiator the new session
/// [`continues`](Session::continues) the old one. Any other init (from a
/// restarted peer, or naming a session this side no longer has) starts
/// afresh. The init's MAC is checked first, before any DH: an init that
/// doesn't carry this peer pair's MAC (from any other peer, or to any
/// other key, or forged) fails with [`Error::Mac`]. One that does but
/// still doesn't decrypt fails with [`Error::Auth`].
///
/// A retransmitted init is also rejected as a replay once the first copy
/// was accepted. The caller should resend its earlier response instead.
pub fn respond(
    local: &PrivateKey,
    peer: &PeerKey,
    init: &[u8],
    local_index: u32,
    newest_seen: Option<Timestamp>,
    current: Option<u32>,
) -> Result<Responded, Error> {
    if packet::classify(init)? != Datagram::Init {
        return Err(Error::UnexpectedType {
            expected: "handshake init",
        });
    }
    if !peer.init_mac_matches(init) {
        return Err(Error::Mac);
    }
    let mut state = builder(local, &peer.public_key)?.build_responder()?;

    let mut payload = [0; INIT_PAYLOAD_LEN];
    let read = state.read_message(&init[PREFIX_LEN..MAC_COVERS], &mut payload)?;
    if read != INIT_PAYLOAD_LEN {
        return Err(Error::Malformed("wrong handshake init payload length"));
    }
    let remote_index = packet::read_u32(&payload);
    let timestamp = Timestamp(packet::read_u64(&payload[INDEX_LEN..]));
    let replaces = packet::read_u32(&payload[INDEX_LEN + TIMESTAMP_LEN..]);
    let continues = replaces != 0 && current == Some(replaces);
    if let Some(newest) = newest_seen
        && timestamp <= newest
    {
        return Err(Error::ReplayedInit {
            newest: newest.0,
            got: timestamp.0,
        });
    }

    let mut datagram = [0; RESPONSE_LEN];
    packet::write_prefix(&mut datagram, TYPE_RESPONSE);
    datagram[PREFIX_LEN..PREFIX_LEN + INDEX_LEN].copy_from_slice(&remote_index.to_be_bytes());
    let mut payload = [0; RESPONSE_PAYLOAD_LEN];
    payload[..INDEX_LEN].copy_from_slice(&local_index.to_be_bytes());
    payload[INDEX_LEN] = u8::from(continues);
    let written = state.write_message(&payload, &mut datagram[PREFIX_LEN + INDEX_LEN..])?;
    debug_assert_eq!(PREFIX_LEN + INDEX_LEN + written, RESPONSE_LEN);

    Ok(Responded {
        datagram,
        session: Session::new(state, local_index, remote_index, continues)?,
        timestamp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn states_built() -> usize {
        STATES_BUILT.with(std::cell::Cell::get)
    }

    #[test]
    fn both_peers_derive_the_same_mac_key() {
        let (a, b, c) = (
            PrivateKey::generate().unwrap(),
            PrivateKey::generate().unwrap(),
            PrivateKey::generate().unwrap(),
        );
        let ab = PeerKey::new(&a, b.public_key());
        assert_eq!(ab.mac_key, PeerKey::new(&b, a.public_key()).mac_key);
        assert_ne!(ab.mac_key, PeerKey::new(&a, c.public_key()).mac_key);
        assert_ne!(ab.mac_key, PeerKey::new(&c, b.public_key()).mac_key);
    }

    #[test]
    fn a_wrong_mac_init_costs_no_dh() {
        let (a, b, c) = (
            PrivateKey::generate().unwrap(),
            PrivateKey::generate().unwrap(),
            PrivateKey::generate().unwrap(),
        );
        let (a_to_b, b_from_a) = (
            PeerKey::new(&a, b.public_key()),
            PeerKey::new(&b, a.public_key()),
        );
        let genuine = initiate(&a, &a_to_b, 1, Timestamp::now(), None)
            .unwrap()
            .datagram;

        // Forged: random bytes behind a valid prefix; a genuine init with
        // its MAC changed; one from C, who knows A's public key but isn't
        // B's peer; and A's init to B arriving at C.
        let mut random = [0; INIT_LEN];
        getrandom::fill(&mut random).unwrap();
        packet::write_prefix(&mut random, TYPE_INIT);
        let mut bad_mac = genuine;
        bad_mac[INIT_LEN - 1] ^= 1;
        let c_to_b = initiate(
            &c,
            &PeerKey::new(&c, b.public_key()),
            1,
            Timestamp::now(),
            None,
        )
        .unwrap()
        .datagram;
        let c_from_a = PeerKey::new(&c, a.public_key());

        let before = states_built();
        for init in [&random, &bad_mac, &c_to_b] {
            assert!(!b_from_a.init_mac_matches(init));
            assert!(matches!(
                respond(&b, &b_from_a, init, 2, None, None),
                Err(Error::Mac)
            ));
        }
        assert!(matches!(
            respond(&c, &c_from_a, &genuine, 2, None, None),
            Err(Error::Mac)
        ));
        assert_eq!(states_built(), before, "a forged init reached a DH");

        // The genuine init passes the MAC check and only then costs a
        // handshake state.
        assert!(b_from_a.init_mac_matches(&genuine));
        respond(&b, &b_from_a, &genuine, 2, None, None).unwrap();
        assert_eq!(states_built(), before + 1);
    }

    #[test]
    fn the_mac_covers_every_init_byte() {
        let (a, b) = (
            PrivateKey::generate().unwrap(),
            PrivateKey::generate().unwrap(),
        );
        let (a_to_b, b_from_a) = (
            PeerKey::new(&a, b.public_key()),
            PeerKey::new(&b, a.public_key()),
        );
        let init = initiate(&a, &a_to_b, 1, Timestamp::now(), None)
            .unwrap()
            .datagram;
        assert!(b_from_a.init_mac_matches(&init));
        for i in 0..INIT_LEN {
            let mut t = init;
            t[i] ^= 0x80;
            assert!(!b_from_a.init_mac_matches(&t), "byte {i} not covered");
        }
        assert!(!b_from_a.init_mac_matches(&init[..INIT_LEN - 1]));
    }

    #[test]
    fn timestamps_strictly_increase() {
        let mut last = Timestamp::now();
        for _ in 0..10_000 {
            let next = Timestamp::now();
            assert!(next > last);
            last = next;
        }
    }

    #[test]
    fn timestamps_track_the_wall_clock() {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let now = u128::from(Timestamp::now().as_nanos());
        assert!(now.abs_diff(wall) < 5_000_000_000);
    }
}
