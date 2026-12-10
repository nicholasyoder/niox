//! Editing config text through the public API.

// Test helpers outside #[test] fns are not covered by clippy.toml.
#![allow(clippy::unwrap_used)]

use std::time::Duration;

use niox_config::edit::{Edit, NewPeer, PeerChanges, Setting, apply, editable, revision};
use niox_config::{AudioMode, ConfigError, Hotkey, PrivateKey, Role, load};

fn pubkey() -> String {
    PrivateKey::generate().unwrap().public_key().to_string()
}

fn private_base64() -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(PrivateKey::generate().unwrap().as_bytes())
}

/// The config nioxd writes on first run.
fn default_text() -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("niox.toml");
    load(&path).unwrap();
    std::fs::read_to_string(&path).unwrap()
}

fn new_peer(name: &str, address: &str, key: &str, role: Role) -> Edit {
    Edit::AddPeer(NewPeer {
        name: name.into(),
        address: address.into(),
        public_key: key.into(),
        role,
        skip: false,
    })
}

fn assert_invalid(result: Result<(String, niox_config::Config), ConfigError>, field: &str) {
    match result {
        Err(ConfigError::Invalid { field: f, message }) => {
            assert_eq!(f, field, "message was {message:?}");
        }
        other => panic!("expected invalid {field}, got {other:?}"),
    }
}

#[test]
fn adding_and_removing_a_peer_round_trips_the_default_config() {
    let original = default_text();
    let key = pubkey();
    let (added, config) = apply(
        &original,
        &[new_peer("desk", "192.168.1.20", &key, Role::Client)],
    )
    .unwrap();
    assert_eq!(config.peers.len(), 1);
    assert_eq!(config.peers[0].name, "desk");
    assert_eq!(config.peers[0].role, Role::Client);
    // Everything that was there is still there, in order, and the new
    // peer comes after the commented-out example, a blank line apart.
    assert!(added.starts_with(original.trim_end()), "{added}");
    assert!(
        added.ends_with(&format!(
            "# skip = false               # keep out of the hotkey's focus cycle\n\n[[peer]]\nname = \"desk\"\naddress = \"192.168.1.20\"\npublic_key = \"{key}\"\nrole = \"client\"\n"
        )),
        "{added}"
    );

    let (removed, config) = apply(
        &added,
        &[Edit::RemovePeer {
            name: "desk".into(),
        }],
    )
    .unwrap();
    assert!(config.peers.is_empty());
    assert_eq!(removed, original);
}

#[test]
fn settings_keep_comments_and_layout() {
    let original = default_text();
    let (text, config) = apply(
        &original,
        &[
            Edit::Set(Setting::AudioMode(Some(AudioMode::FollowFocus))),
            Edit::Set(Setting::AudioLatencyMs(Some(120))),
            Edit::Set(Setting::AudioEnabled(Some(false))),
            Edit::Set(Setting::NioxEnabled(Some(false))),
            Edit::Set(Setting::Hotkey(Some(vec![29, 56]))),
            Edit::Set(Setting::Port(Some(4800))),
        ],
    )
    .unwrap();
    assert_eq!(config.audio.mode, AudioMode::FollowFocus);
    assert_eq!(config.audio.latency, Duration::from_millis(120));
    assert!(!config.audio.enabled);
    assert!(!config.niox.enabled);
    assert_eq!(
        config.km.hotkey,
        Hotkey {
            key1: 29,
            key2: Some(56)
        }
    );
    assert_eq!(config.transport.port, 4800);
    // Only the values changed.
    let expected = original
        .replace("mode = \"always-mix\"", "mode = \"follow-focus\"")
        .replace("latency_ms = 200", "latency_ms = 120")
        .replace("enabled = true", "enabled = false")
        .replace("hotkey = [125, 41]", "hotkey = [29, 56]")
        .replace("port = 4777", "port = 4800");
    assert_eq!(text, expected);
}

#[test]
fn turning_niox_off_on_a_bare_config() {
    let bare = format!("[identity]\nprivate_key = \"{}\"\n", private_base64());
    assert!(editable(&bare).unwrap().enabled);
    let (text, config) = apply(&bare, &[Edit::Set(Setting::NioxEnabled(Some(false)))]).unwrap();
    assert!(text.contains("[niox]\nenabled = false\n"), "{text}");
    assert!(!config.niox.enabled);
    assert!(!editable(&text).unwrap().enabled);
    // And unsetting it takes the table away again, back to the default.
    let (text, config) = apply(&text, &[Edit::Set(Setting::NioxEnabled(None))]).unwrap();
    assert_eq!(text, bare);
    assert!(config.niox.enabled);
}

#[test]
fn unsetting_a_field_restores_its_default() {
    let original = default_text();
    let (text, config) = apply(&original, &[Edit::Set(Setting::Hotkey(None))]).unwrap();
    assert!(!text.contains("hotkey ="));
    assert_eq!(config.km.hotkey, niox_config::DEFAULT_HOTKEY);
    // Unsetting what isn't there changes nothing.
    let bare = format!("[identity]\nprivate_key = \"{}\"\n", private_base64());
    let (same, _) = apply(&bare, &[Edit::Set(Setting::AudioMode(None))]).unwrap();
    assert_eq!(same, bare);
    // A table set up by one edit and emptied by another goes away again,
    // but one with comments stays.
    let (set, _) = apply(
        &bare,
        &[Edit::Set(Setting::AudioMode(Some(AudioMode::FollowFocus)))],
    )
    .unwrap();
    assert!(set.contains("[audio]\nmode = \"follow-focus\"\n"), "{set}");
    let (unset, _) = apply(&set, &[Edit::Set(Setting::AudioMode(None))]).unwrap();
    assert_eq!(unset, bare);
    let commented = format!("{bare}\n# audio\n[audio]\nmode = \"always-mix\"\n");
    let (unset, _) = apply(&commented, &[Edit::Set(Setting::AudioMode(None))]).unwrap();
    assert_eq!(unset, format!("{bare}\n# audio\n[audio]\n"));
}

#[test]
fn a_missing_table_is_added_before_the_peers() {
    let key = pubkey();
    let original = format!(
        "# mine\n[identity]\nprivate_key = \"{}\"\n\n[[peer]]\nname = \"desk\"\naddress = \"10.0.0.2\"\npublic_key = \"{key}\"\nrole = \"client\"\n",
        private_base64()
    );
    let (text, config) = apply(
        &original,
        &[Edit::Set(Setting::AudioMode(Some(AudioMode::FollowFocus)))],
    )
    .unwrap();
    assert_eq!(config.audio.mode, AudioMode::FollowFocus);
    let audio = text.find("[audio]").unwrap();
    assert!(audio < text.find("[[peer]]").unwrap(), "{text}");
    assert!(audio > text.find("[identity]").unwrap(), "{text}");
    assert!(text.starts_with("# mine\n"));
}

#[test]
fn a_peer_is_changed_in_place() {
    let original = default_text();
    let (desk, laptop) = (pubkey(), pubkey());
    let (text, _) = apply(
        &original,
        &[
            new_peer("desk", "10.0.0.2", &desk, Role::Client),
            new_peer("laptop", "10.0.0.3", &laptop, Role::Client),
        ],
    )
    .unwrap();
    // Peers are a blank line apart.
    assert!(
        text.contains("role = \"client\"\n\n[[peer]]\nname = \"laptop\"\n"),
        "{text}"
    );
    // A hand-written comment on a field survives a change to it.
    let text = text.replace(
        "address = \"10.0.0.2\"",
        "address = \"10.0.0.2\" # the study",
    );
    let (text, config) = apply(
        &text,
        &[Edit::SetPeer {
            name: "desk".into(),
            changes: PeerChanges {
                name: Some("study".into()),
                address: Some("study.lan".into()),
                role: Some(Role::Host),
                ..PeerChanges::default()
            },
        }],
    )
    .unwrap();
    assert!(
        text.contains("address = \"study.lan\" # the study\n"),
        "{text}"
    );
    let study = &config.peers[0];
    assert_eq!(study.name, "study");
    assert_eq!(study.address.host(), "study.lan");
    assert_eq!(study.public_key.to_string(), desk);
    assert_eq!(study.role, Role::Host);
    assert_eq!(config.peers[1].name, "laptop");

    // Removing one of several leaves the rest alone.
    let (text, config) = apply(
        &text,
        &[Edit::RemovePeer {
            name: "study".into(),
        }],
    )
    .unwrap();
    assert_eq!(config.peers.len(), 1);
    assert!(!text.contains("study"));
}

#[test]
fn invalid_results_name_the_field() {
    let original = default_text();
    assert_invalid(
        apply(&original, &[Edit::Set(Setting::AudioLatencyMs(Some(5)))]),
        "audio.latency_ms",
    );
    assert_invalid(
        apply(&original, &[Edit::Set(Setting::Hotkey(Some(vec![])))]),
        "km.hotkey",
    );
    assert_invalid(
        apply(&original, &[Edit::Set(Setting::Port(Some(0)))]),
        "transport.port",
    );
    assert_invalid(
        apply(
            &original,
            &[new_peer("desk", "10.0.0.2", "not a key", Role::Client)],
        ),
        "peer[0] (\"desk\").public_key",
    );
    let key = pubkey();
    assert_invalid(
        apply(
            &original,
            &[
                new_peer("desk", "10.0.0.2", &key, Role::Client),
                new_peer("desk", "10.0.0.3", &pubkey(), Role::Client),
            ],
        ),
        "peer[1] (\"desk\").name",
    );
    assert_invalid(
        apply(
            &original,
            &[Edit::RemovePeer {
                name: "nope".into(),
            }],
        ),
        "peer",
    );
    let (text, _) = apply(
        &original,
        &[new_peer("desk", "10.0.0.2", &key, Role::Client)],
    )
    .unwrap();
    assert_invalid(
        apply(
            &text,
            &[Edit::SetPeer {
                name: "nope".into(),
                changes: PeerChanges::default(),
            }],
        ),
        "peer",
    );
}

#[test]
fn editable_has_no_private_key_and_addresses_as_written() {
    let original = default_text();
    let key = pubkey();
    let (text, _) = apply(
        &original,
        &[new_peer("desk", " 10.0.0.2 ", &key, Role::Client)],
    )
    .unwrap();
    let view = editable(&text).unwrap();
    assert_eq!(view.revision, revision(&text));
    assert_ne!(view.revision, revision(&original));
    assert_eq!(view.port, 4777);
    assert_eq!(view.hotkey, niox_config::DEFAULT_HOTKEY);
    assert_eq!(view.audio, niox_config::Audio::default());
    assert_eq!(view.peers.len(), 1);
    assert_eq!(view.peers[0].address, "10.0.0.2");
    assert_eq!(view.peers[0].public_key.to_string(), key);
    assert!(!format!("{view:?}").contains("private"));
}

#[test]
fn revisions_follow_every_change() {
    let a = revision("a = 1\n");
    assert_eq!(a, revision("a = 1\n"));
    assert_ne!(a, revision("a = 1 \n"));
    assert_eq!(a.len(), 32);
}

#[test]
fn setting_fields_are_named_as_in_errors() {
    assert_eq!(Setting::AudioMode(None).field(), "audio.mode");
    assert_eq!(Setting::Port(None).field(), "transport.port");
}

#[test]
fn toggling_peer_skip_writes_and_cleans_up_while_keeping_comments() {
    let original = default_text();
    let key = pubkey();
    let (added, config) = apply(
        &original,
        &[Edit::AddPeer(NewPeer {
            name: "desk".into(),
            address: "10.0.0.2".into(),
            public_key: key.clone(),
            role: Role::Client,
            skip: true,
        })],
    )
    .unwrap();
    assert!(config.peers[0].skip);
    assert!(added.contains("skip = true\n"), "{added}");
    assert!(editable(&added).unwrap().peers[0].skip);

    // Clearing skip removes the line when it has no comment.
    let (unskipped, config) = apply(
        &added,
        &[Edit::SetPeer {
            name: "desk".into(),
            changes: PeerChanges {
                skip: Some(false),
                ..PeerChanges::default()
            },
        }],
    )
    .unwrap();
    assert!(!config.peers[0].skip);
    assert!(!unskipped.contains("\nskip ="), "{unskipped}");

    // Setting skip back on writes `skip = true`, and a comment on it
    // survives clearing it again.
    let (reskipped, _) = apply(
        &unskipped,
        &[Edit::SetPeer {
            name: "desk".into(),
            changes: PeerChanges {
                skip: Some(true),
                ..PeerChanges::default()
            },
        }],
    )
    .unwrap();
    let commented = reskipped.replace("skip = true", "skip = true # TV in the living room");
    let (cleared, config) = apply(
        &commented,
        &[Edit::SetPeer {
            name: "desk".into(),
            changes: PeerChanges {
                skip: Some(false),
                ..PeerChanges::default()
            },
        }],
    )
    .unwrap();
    assert!(!config.peers[0].skip);
    assert!(
        cleared.contains("skip = false # TV in the living room\n"),
        "{cleared}"
    );
}
