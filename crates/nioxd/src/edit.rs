//! Config edits from the control socket: nioxd is the only writer of its
//! config, so front ends send edits instead of writing the file.
//!
//! An edit names the revision of the file it was made against. nioxd
//! rereads the file, refuses the edit if it has changed since (a hand
//! edit, or another front end's), applies it to the text as written
//! (niox-config's [`edit`](niox_config::edit), which keeps comments and
//! layout), validates the result, writes it atomically, and reloads as
//! if sent `SIGHUP`. Anything that fails before the write leaves the
//! file untouched.

use std::path::{Path, PathBuf};

use niox_config::edit::{self as config_edit, Editable, NewPeer, PeerChanges, Setting};
use niox_config::{Config, ConfigError};
use niox_ipc::{self as ipc, ConfigView, Edited, Refusal};

/// The config file, as edits see it.
#[derive(Debug)]
pub struct ConfigFile {
    path: PathBuf,
}

impl ConfigFile {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<String, Refusal> {
        std::fs::read_to_string(&self.path)
            .map_err(|e| format!("reading {}: {e}", self.path.display()).into())
    }

    /// The file's editable part.
    pub fn view(&self) -> Result<ConfigView, Refusal> {
        let text = self.read()?;
        config_edit::editable(&text)
            .map(view)
            .map_err(|e| self.invalid(&e))
    }

    /// Applies `edits` if the file is still at `revision`, writes it, and
    /// hands the new config to `reload`, returning what it changed. The
    /// caller serializes this with reloads, so nothing else reads or
    /// writes the file meanwhile (a hand edit still could).
    pub fn edit(
        &self,
        revision: &str,
        edits: &[ipc::Edit],
        reload: impl FnOnce(Config) -> anyhow::Result<Vec<String>>,
    ) -> Result<Edited, Refusal> {
        let text = self.read()?;
        if config_edit::revision(&text) != revision {
            return Err(Refusal {
                message: format!(
                    "{} has changed since this edit was made; reread it and try again",
                    self.path.display()
                ),
                field: None,
                stale: true,
            });
        }
        let edits: Vec<_> = edits.iter().map(config_edit_of).collect();
        let (text, config) = config_edit::apply(&text, &edits).map_err(|e| self.invalid(&e))?;
        niox_config::write(&self.path, &text)
            .map_err(|e| Refusal::from(format!("{:#}", anyhow::Error::from(e))))?;
        let changes = reload(config).map_err(|e| {
            Refusal::from(format!(
                "the edit was written, but applying it failed: {e:#}"
            ))
        })?;
        Ok(Edited {
            revision: config_edit::revision(&text),
            changes,
        })
    }

    /// A refusal for a config that doesn't validate, naming the field.
    fn invalid(&self, e: &ConfigError) -> Refusal {
        Refusal {
            message: format!("invalid config {}: {e}", self.path.display()),
            field: match e {
                ConfigError::Invalid { field, .. } if !field.is_empty() => Some(field.clone()),
                _ => None,
            },
            stale: false,
        }
    }
}

fn view(e: Editable) -> ConfigView {
    ConfigView {
        revision: e.revision,
        port: e.port,
        hotkey: e.hotkey.codes(),
        enabled: e.enabled,
        audio: crate::km::audio_settings(&e.audio),
        peers: e
            .peers
            .into_iter()
            .map(|p| ipc::PeerConfig {
                name: p.name,
                address: p.address,
                public_key: p.public_key.to_string(),
                role: crate::km::ipc_role(p.role),
                skip: p.skip,
            })
            .collect(),
    }
}

fn config_edit_of(edit: &ipc::Edit) -> config_edit::Edit {
    use config_edit::Edit as E;
    match edit {
        ipc::Edit::AddPeer { peer } => E::AddPeer(NewPeer {
            name: peer.name.clone(),
            address: peer.address.clone(),
            public_key: peer.public_key.clone(),
            role: config_role(peer.role),
            skip: peer.skip,
        }),
        ipc::Edit::SetPeer { name, changes } => E::SetPeer {
            name: name.clone(),
            changes: PeerChanges {
                name: changes.name.clone(),
                address: changes.address.clone(),
                public_key: changes.public_key.clone(),
                role: changes.role.map(config_role),
                skip: changes.skip,
            },
        },
        ipc::Edit::RemovePeer { name } => E::RemovePeer { name: name.clone() },
        ipc::Edit::Set(setting) => E::Set(match setting {
            ipc::Setting::NioxEnabled(v) => Setting::NioxEnabled(*v),
            ipc::Setting::Port(v) => Setting::Port(*v),
            ipc::Setting::Hotkey(v) => Setting::Hotkey(v.clone()),
            ipc::Setting::AudioEnabled(v) => Setting::AudioEnabled(*v),
            ipc::Setting::AudioMode(v) => Setting::AudioMode(v.map(|m| match m {
                ipc::AudioMode::AlwaysMix => niox_config::AudioMode::AlwaysMix,
                ipc::AudioMode::FollowFocus => niox_config::AudioMode::FollowFocus,
            })),
            ipc::Setting::AudioLatencyMs(v) => Setting::AudioLatencyMs(*v),
        }),
    }
}

fn config_role(role: ipc::Role) -> niox_config::Role {
    match role {
        ipc::Role::Host => niox_config::Role::Host,
        ipc::Role::Client => niox_config::Role::Client,
    }
}

#[cfg(test)]
mod tests {
    //! Edits end to end over a control socket in a temporary directory,
    //! with the reload faked.

    use std::fs;
    use std::sync::{Arc, Mutex};

    use niox_ipc::{
        AudioChannel, AudioMode, Client, ClientError, Edit, PeerConfig, Publisher, Server,
        Setting as IpcSetting, Target,
    };

    use super::*;

    /// Serves edits to a config file in a temporary directory, recording
    /// each config it reloads.
    struct Handler {
        file: ConfigFile,
        reloaded: Arc<Mutex<Vec<Config>>>,
    }

    impl ipc::Handler for Handler {
        fn focus(&self, _: &Target) -> Result<(), String> {
            Err("not here".into())
        }
        fn reload(&self) -> Result<Vec<String>, String> {
            Err("not here".into())
        }
        fn config(&self) -> Result<ConfigView, Refusal> {
            self.file.view()
        }
        fn edit(
            &self,
            _uid: Option<u32>,
            revision: &str,
            edits: &[Edit],
        ) -> Result<Edited, Refusal> {
            self.file.edit(revision, edits, |config| {
                self.reloaded.lock().unwrap().push(config);
                Ok(vec!["reloaded".into()])
            })
        }
        fn capture_hotkey(&self) -> Result<ipc::Capture, String> {
            Err("not here".into())
        }
        fn audio_channel(&self, _: Option<AudioChannel>) {}
        fn active_uid(&self) -> Option<u32> {
            None
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        config: PathBuf,
        reloaded: Arc<Mutex<Vec<Config>>>,
        _server: Server,
    }

    impl Fixture {
        /// A first-run config, with a comment of our own added.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("niox.toml");
            niox_config::load(&config).unwrap();
            let text = fs::read_to_string(&config)
                .unwrap()
                .replace("latency_ms = 200", "latency_ms = 200 # tuned for the study");
            fs::write(&config, text).unwrap();
            let reloaded = Arc::default();
            let handler = Handler {
                file: ConfigFile::new(&config),
                reloaded: Arc::clone(&reloaded),
            };
            let status = crate::km::status(&niox_config::read(&config).unwrap(), None);
            let server = Server::start(
                &dir.path().join("niox.sock"),
                None,
                Publisher::new(status),
                handler,
            )
            .unwrap();
            Self {
                dir,
                config,
                reloaded,
                _server: server,
            }
        }

        fn client(&self) -> Client {
            Client::connect(&self.dir.path().join("niox.sock")).unwrap()
        }

        fn text(&self) -> String {
            fs::read_to_string(&self.config).unwrap()
        }
    }

    fn refusal(result: Result<Edited, ClientError>) -> (String, Option<String>, bool) {
        match result {
            Err(ClientError::Refused {
                message,
                field,
                stale,
            }) => (message, field, stale),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn an_edit_round_trips_with_comments_intact() {
        let f = Fixture::new();
        let mut c = f.client();
        let before = c.config().unwrap();
        assert_eq!(before.revision, config_edit::revision(&f.text()));
        assert_eq!(before.audio.latency_ms, 200);

        let key = niox_config::PrivateKey::generate()
            .unwrap()
            .public_key()
            .to_string();
        let edited = c
            .edit(
                &before.revision,
                vec![
                    Edit::Set(IpcSetting::AudioMode(Some(AudioMode::FollowFocus))),
                    Edit::Set(IpcSetting::AudioLatencyMs(Some(150))),
                    Edit::AddPeer {
                        peer: PeerConfig {
                            name: "desk".into(),
                            address: "192.168.1.20".into(),
                            public_key: key.clone(),
                            role: ipc::Role::Client,
                            skip: false,
                        },
                    },
                ],
            )
            .unwrap();
        assert_eq!(edited.changes, ["reloaded"]);
        let text = f.text();
        assert_eq!(edited.revision, config_edit::revision(&text));
        assert!(
            text.contains("latency_ms = 150 # tuned for the study\n"),
            "{text}"
        );
        assert!(text.contains("mode = \"follow-focus\"\n"), "{text}");
        // The comments explaining each field are all still there.
        assert!(
            text.contains("# \"always-mix\" plays every client"),
            "{text}"
        );
        assert!(text.contains("# One [[peer]] table per machine"), "{text}");

        // The reload got the edited config, and a reread sees it too.
        let reloaded = f.reloaded.lock().unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].peers[0].name, "desk");
        assert_eq!(reloaded[0].audio.mode, niox_config::AudioMode::FollowFocus);
        let after = c.config().unwrap();
        assert_eq!(after.revision, edited.revision);
        assert_eq!(
            after.peers,
            [PeerConfig {
                name: "desk".into(),
                address: "192.168.1.20".into(),
                public_key: key,
                role: ipc::Role::Client,
                skip: false,
            }]
        );
    }

    #[test]
    fn an_invalid_edit_is_refused_without_touching_the_file() {
        let f = Fixture::new();
        let mut c = f.client();
        let before = f.text();
        let revision = c.config().unwrap().revision;
        let (message, field, stale) = refusal(c.edit(
            &revision,
            vec![
                Edit::Set(IpcSetting::AudioMode(Some(AudioMode::FollowFocus))),
                Edit::Set(IpcSetting::AudioLatencyMs(Some(5))),
            ],
        ));
        assert_eq!(field.as_deref(), Some("audio.latency_ms"));
        assert!(message.contains("out of range"), "{message}");
        assert!(!stale);
        let (_, field, _) = refusal(c.edit(
            &revision,
            vec![Edit::AddPeer {
                peer: PeerConfig {
                    name: "desk".into(),
                    address: "192.168.1.20".into(),
                    public_key: "not a key".into(),
                    role: ipc::Role::Client,
                    skip: false,
                },
            }],
        ));
        assert_eq!(field.as_deref(), Some("peer[0] (\"desk\").public_key"));
        assert_eq!(f.text(), before);
        assert!(f.reloaded.lock().unwrap().is_empty());
        // The revision still holds.
        c.edit(&revision, vec![]).unwrap();
    }

    #[test]
    fn a_stale_edit_is_refused_without_touching_the_file() {
        let f = Fixture::new();
        let mut c = f.client();
        let revision = c.config().unwrap().revision;
        // A hand edit after the front end read the config.
        let hand = f.text().replace("port = 4777", "port = 4800");
        fs::write(&f.config, &hand).unwrap();

        let (message, field, stale) = refusal(c.edit(
            &revision,
            vec![Edit::Set(IpcSetting::AudioEnabled(Some(false)))],
        ));
        assert!(stale, "{message}");
        assert_eq!(field, None);
        assert_eq!(f.text(), hand);
        assert!(f.reloaded.lock().unwrap().is_empty());

        // Against the new revision it goes through, keeping the hand edit.
        let config = c.config().unwrap();
        assert_eq!(config.port, 4800);
        c.edit(
            &config.revision,
            vec![Edit::Set(IpcSetting::AudioEnabled(Some(false)))],
        )
        .unwrap();
        let text = f.text();
        assert!(text.contains("port = 4800"));
        assert!(text.contains("enabled = false"));
    }

    #[test]
    fn an_invalid_file_is_reported_by_field() {
        let f = Fixture::new();
        let text = f.text().replace("latency_ms = 200", "latency_ms = 1");
        fs::write(&f.config, text).unwrap();
        match f.client().config() {
            Err(ClientError::Refused { field, .. }) => {
                assert_eq!(field.as_deref(), Some("audio.latency_ms"));
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}
