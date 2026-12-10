//! What an in-place reload changes: the running config's peers and ids
//! against a new config, worked out without touching anything, so
//! [`Running::apply`](super::Running) only has to carry it out.

use niox_config::{Config, Peer, Role};
use niox_transport::PeerId;

/// The peer changes between a running config and a new one with the
/// same identity and port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Diff {
    /// The transport id of each of the new config's peers, in its order:
    /// a kept peer's old id, or the next free one for an added peer.
    pub ids: Vec<PeerId>,
    /// Peers in both configs, matched by public key, in the new config's
    /// order.
    pub kept: Vec<Kept>,
    /// Peers only in the new config, as indexes into its peers. Their ids
    /// (in `ids`) are the ones the transport gives them when they're added
    /// in this order.
    pub added: Vec<usize>,
    /// Peers only in the running config, with their old ids.
    pub removed: Vec<(PeerId, Peer)>,
    /// What happens to the host side (grabbing the local devices).
    pub host: HostSide,
}

/// A peer in both configs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Kept {
    pub id: PeerId,
    /// Its index in the new config.
    pub index: usize,
    /// As the running config has it.
    pub old: Peer,
}

impl Kept {
    /// The peer as the new config has it.
    pub fn peer<'a>(&self, config: &'a Config) -> &'a Peer {
        &config.peers[self.index]
    }

    pub fn renamed(&self, config: &Config) -> bool {
        self.old.name != self.peer(config).name
    }

    pub fn readdressed(&self, config: &Config) -> bool {
        self.old.address != self.peer(config).address
    }

    pub fn reroled(&self, config: &Config) -> bool {
        self.old.role != self.peer(config).role
    }

    pub fn reskipped(&self, config: &Config) -> bool {
        self.old.skip != self.peer(config).skip
    }

    /// Whether the transport needs telling (a rename or new address).
    pub fn updated(&self, config: &Config) -> bool {
        self.renamed(config) || self.readdressed(config)
    }
}

/// Whether this machine hosts any clients before and after the reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostSide {
    /// No clients before or after.
    Off,
    /// The first client was added (or a peer re-roled to client).
    Starts,
    /// Clients before and after (perhaps different ones).
    Stays,
    /// The last client is gone.
    Stops,
}

/// Works out what reloading from `old` (whose peers have `old_ids`) to
/// `new` changes. Peers are matched by public key, which is what a
/// session is with, so a kept peer may have a new name, address, or role.
/// `next_id` is the id the transport will give the next peer added.
pub(super) fn diff(old: &Config, old_ids: &[PeerId], next_id: PeerId, new: &Config) -> Diff {
    let mut next_id = next_id;
    let mut ids = Vec::with_capacity(new.peers.len());
    let mut kept = Vec::new();
    let mut added = Vec::new();
    for (index, peer) in new.peers.iter().enumerate() {
        match old_ids
            .iter()
            .zip(&old.peers)
            .find(|(_, o)| o.public_key == peer.public_key)
        {
            Some((&id, o)) => {
                ids.push(id);
                kept.push(Kept {
                    id,
                    index,
                    old: o.clone(),
                });
            }
            None => {
                ids.push(next_id);
                added.push(index);
                next_id = PeerId::new(next_id.index() + 1);
            }
        }
    }
    let removed = old_ids
        .iter()
        .zip(&old.peers)
        .filter(|(id, _)| !ids.contains(id))
        .map(|(&id, p)| (id, p.clone()))
        .collect();
    let has_clients = |c: &Config| c.peers.iter().any(|p| p.role == Role::Client);
    let host = match (has_clients(old), has_clients(new)) {
        (false, false) => HostSide::Off,
        (false, true) => HostSide::Starts,
        (true, true) => HostSide::Stays,
        (true, false) => HostSide::Stops,
    };
    Diff {
        ids,
        kept,
        added,
        removed,
        host,
    }
}

impl Diff {
    /// One line per change, for the reload's reply and the log.
    pub fn describe(&self, new: &Config) -> Vec<String> {
        let mut lines = Vec::new();
        let mut added = self.added.iter().peekable();
        for (index, peer) in new.peers.iter().enumerate() {
            if added.next_if(|&&i| i == index).is_some() {
                let skip = if peer.role == Role::Client && peer.skip {
                    ", skipped"
                } else {
                    ""
                };
                lines.push(format!(
                    "peer {:?} added ({}, {}{skip})",
                    peer.name,
                    peer.role.as_str(),
                    peer.address
                ));
                continue;
            }
            let Some(k) = self.kept.iter().find(|k| k.index == index) else {
                continue;
            };
            if k.renamed(new) {
                lines.push(format!("peer {:?} renamed to {:?}", k.old.name, peer.name));
            }
            if k.readdressed(new) {
                lines.push(format!(
                    "peer {:?} address changed to {}",
                    peer.name, peer.address
                ));
            }
            if k.reroled(new) {
                lines.push(format!(
                    "peer {:?} role changed to {}",
                    peer.name,
                    peer.role.as_str()
                ));
            }
            if k.reskipped(new) {
                lines.push(if peer.skip {
                    format!("peer {:?} skipped in focus cycle", peer.name)
                } else {
                    format!("peer {:?} included in focus cycle", peer.name)
                });
            }
        }
        for (_, p) in &self.removed {
            lines.push(format!("peer {:?} removed", p.name));
        }
        match self.host {
            HostSide::Starts => {
                lines.push("now hosting clients; grabbing the local keyboards and mice".into())
            }
            HostSide::Stops => {
                lines.push("no clients left; releasing the local keyboards and mice".into())
            }
            HostSide::Off | HostSide::Stays => {}
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use niox_config::{
        Audio, DEFAULT_HOTKEY, Identity, Km, PeerAddress, PrivateKey, PublicKey, Transport,
    };

    use super::*;

    fn key() -> PublicKey {
        PrivateKey::generate().unwrap().public_key()
    }

    fn peer(name: &str, address: &str, key: PublicKey, role: Role) -> Peer {
        Peer {
            name: name.into(),
            address: PeerAddress::parse(address, 7357).unwrap(),
            public_key: key,
            role,
            skip: false,
        }
    }

    fn config(peers: Vec<Peer>) -> Config {
        let private_key = PrivateKey::generate().unwrap();
        Config {
            identity: Identity {
                public_key: private_key.public_key(),
                private_key,
            },
            niox: Default::default(),
            transport: Transport { port: 7357 },
            km: Km {
                hotkey: DEFAULT_HOTKEY,
            },
            audio: Audio::default(),
            peers,
        }
    }

    /// Ids as a fresh endpoint numbers its startup peers.
    fn ids(n: usize) -> Vec<PeerId> {
        (0..n).map(PeerId::new).collect()
    }

    fn id(n: usize) -> PeerId {
        PeerId::new(n)
    }

    #[test]
    fn unchanged_config_changes_nothing() {
        let (a, b) = (key(), key());
        let old = config(vec![
            peer("a", "10.0.0.1", a, Role::Client),
            peer("b", "10.0.0.2", b, Role::Host),
        ]);
        let d = diff(&old, &ids(2), id(2), &old.clone());
        assert_eq!(d.ids, ids(2));
        assert_eq!(d.kept.len(), 2);
        assert!(d.kept.iter().all(|k| !k.updated(&old) && !k.reroled(&old)));
        assert!(d.added.is_empty());
        assert!(d.removed.is_empty());
        assert_eq!(d.host, HostSide::Stays);
        assert!(d.describe(&old).is_empty());
    }

    #[test]
    fn rename_keeps_the_id() {
        let a = key();
        let old = config(vec![peer("a", "10.0.0.1", a, Role::Host)]);
        let new = config(vec![peer("alpha", "10.0.0.1", a, Role::Host)]);
        let d = diff(&old, &ids(1), id(1), &new);
        assert_eq!(d.ids, vec![id(0)]);
        let k = &d.kept[0];
        assert!(k.renamed(&new) && !k.readdressed(&new) && !k.reroled(&new));
        assert!(k.updated(&new));
        assert!(d.added.is_empty() && d.removed.is_empty());
        assert_eq!(d.describe(&new), ["peer \"a\" renamed to \"alpha\""]);
    }

    #[test]
    fn readdress_keeps_the_id() {
        let a = key();
        let old = config(vec![peer("a", "10.0.0.1", a, Role::Host)]);
        let new = config(vec![peer("a", "a.lan:9000", a, Role::Host)]);
        let d = diff(&old, &ids(1), id(1), &new);
        assert_eq!(d.ids, vec![id(0)]);
        let k = &d.kept[0];
        assert!(!k.renamed(&new) && k.readdressed(&new) && !k.reroled(&new));
        assert!(k.updated(&new));
        assert_eq!(
            d.describe(&new),
            ["peer \"a\" address changed to a.lan:9000"]
        );
    }

    #[test]
    fn rerole_keeps_the_id_and_moves_the_host_side() {
        let a = key();
        let old = config(vec![peer("a", "10.0.0.1", a, Role::Host)]);
        let new = config(vec![peer("a", "10.0.0.1", a, Role::Client)]);
        let d = diff(&old, &ids(1), id(1), &new);
        assert_eq!(d.ids, vec![id(0)]);
        let k = &d.kept[0];
        assert!(k.reroled(&new) && !k.updated(&new));
        assert_eq!(d.host, HostSide::Starts);
        assert_eq!(
            d.describe(&new),
            [
                "peer \"a\" role changed to client",
                "now hosting clients; grabbing the local keyboards and mice"
            ]
        );

        // And back.
        let d = diff(&new, &ids(1), id(1), &old);
        assert!(d.kept[0].reroled(&old));
        assert_eq!(d.host, HostSide::Stops);
    }

    #[test]
    fn same_name_with_a_new_key_is_a_different_peer() {
        let old = config(vec![peer("a", "10.0.0.1", key(), Role::Host)]);
        let new = config(vec![peer("a", "10.0.0.1", key(), Role::Host)]);
        let d = diff(&old, &ids(1), id(1), &new);
        assert_eq!(d.ids, vec![id(1)]);
        assert!(d.kept.is_empty());
        assert_eq!(d.added, [0]);
        assert_eq!(d.removed, [(id(0), old.peers[0].clone())]);
        assert_eq!(
            d.describe(&new),
            [
                "peer \"a\" added (host, 10.0.0.1:7357)",
                "peer \"a\" removed"
            ]
        );
    }

    #[test]
    fn added_peers_take_the_next_ids_in_order() {
        let (a, b, c) = (key(), key(), key());
        let old = config(vec![peer("a", "10.0.0.1", a, Role::Host)]);
        let new = config(vec![
            peer("b", "10.0.0.2", b, Role::Host),
            peer("a", "10.0.0.1", a, Role::Host),
            peer("c", "10.0.0.3", c, Role::Host),
        ]);
        // The transport has handed out ids up to 4 before (peers added and
        // removed by earlier reloads), so the next is 5.
        let d = diff(&old, &[id(3)], id(5), &new);
        assert_eq!(d.ids, vec![id(5), id(3), id(6)]);
        assert_eq!(d.added, [0, 2]);
        assert_eq!(d.kept[0].id, id(3));
        assert_eq!(d.kept[0].index, 1);
        assert!(d.removed.is_empty());
        assert_eq!(d.host, HostSide::Off);
    }

    #[test]
    fn removed_peers_keep_their_old_ids() {
        let (a, b, c) = (key(), key(), key());
        let old = config(vec![
            peer("a", "10.0.0.1", a, Role::Client),
            peer("b", "10.0.0.2", b, Role::Client),
            peer("c", "10.0.0.3", c, Role::Host),
        ]);
        let new = config(vec![peer("b", "10.0.0.2", b, Role::Client)]);
        let d = diff(&old, &[id(4), id(1), id(2)], id(5), &new);
        assert_eq!(d.ids, vec![id(1)]);
        assert_eq!(
            d.removed,
            [(id(4), old.peers[0].clone()), (id(2), old.peers[2].clone())]
        );
        assert_eq!(d.host, HostSide::Stays);
        assert_eq!(
            d.describe(&new),
            ["peer \"a\" removed", "peer \"c\" removed"]
        );
    }

    #[test]
    fn removing_the_last_client_stops_the_host_side() {
        let (a, b) = (key(), key());
        let old = config(vec![
            peer("a", "10.0.0.1", a, Role::Client),
            peer("b", "10.0.0.2", b, Role::Host),
        ]);
        let new = config(vec![peer("b", "10.0.0.2", b, Role::Host)]);
        let d = diff(&old, &ids(2), id(2), &new);
        assert_eq!(d.host, HostSide::Stops);
        assert_eq!(d.removed, [(id(0), old.peers[0].clone())]);
        assert_eq!(
            d.describe(&new),
            [
                "peer \"a\" removed",
                "no clients left; releasing the local keyboards and mice"
            ]
        );
    }

    #[test]
    fn adding_the_first_client_starts_the_host_side() {
        let (a, b) = (key(), key());
        let old = config(vec![peer("a", "10.0.0.1", a, Role::Host)]);
        let new = config(vec![
            peer("a", "10.0.0.1", a, Role::Host),
            peer("b", "10.0.0.2", b, Role::Client),
        ]);
        let d = diff(&old, &ids(1), id(1), &new);
        assert_eq!(d.host, HostSide::Starts);
        assert_eq!(d.ids, vec![id(0), id(1)]);
        assert_eq!(d.added, [1]);
    }

    #[test]
    fn every_change_at_once() {
        let (a, b, c, d_key) = (key(), key(), key(), key());
        let old = config(vec![
            peer("a", "10.0.0.1", a, Role::Client),
            peer("b", "10.0.0.2", b, Role::Host),
            peer("c", "10.0.0.3", c, Role::Client),
        ]);
        let new = config(vec![
            peer("b2", "10.0.0.20", b, Role::Client),
            peer("d", "10.0.0.4", d_key, Role::Host),
            peer("a", "10.0.0.1", a, Role::Client),
        ]);
        let d = diff(&old, &ids(3), id(3), &new);
        assert_eq!(d.ids, vec![id(1), id(3), id(0)]);
        assert_eq!(d.added, [1]);
        assert_eq!(d.removed, [(id(2), old.peers[2].clone())]);
        assert_eq!(d.host, HostSide::Stays);
        let updated: Vec<PeerId> = d
            .kept
            .iter()
            .filter(|k| k.updated(&new))
            .map(|k| k.id)
            .collect();
        assert_eq!(updated, [id(1)]);
        assert_eq!(
            d.describe(&new),
            [
                "peer \"b\" renamed to \"b2\"",
                "peer \"b2\" address changed to 10.0.0.20:7357",
                "peer \"b2\" role changed to client",
                "peer \"d\" added (host, 10.0.0.4:7357)",
                "peer \"c\" removed",
            ]
        );
    }

    #[test]
    fn toggling_skip_keeps_the_id_without_updating_the_transport() {
        let a = key();
        let old = config(vec![peer("a", "10.0.0.1", a, Role::Client)]);
        let mut skipped = peer("a", "10.0.0.1", a, Role::Client);
        skipped.skip = true;
        let new = config(vec![skipped]);
        let d = diff(&old, &ids(1), id(1), &new);
        assert_eq!(d.ids, [id(0)]);
        assert!(d.kept[0].reskipped(&new));
        assert!(!d.kept[0].updated(&new));
        assert_eq!(d.describe(&new), ["peer \"a\" skipped in focus cycle"]);

        let back = diff(&new, &ids(1), id(1), &old);
        assert!(back.kept[0].reskipped(&old));
        assert_eq!(back.describe(&old), ["peer \"a\" included in focus cycle"]);
    }
}
