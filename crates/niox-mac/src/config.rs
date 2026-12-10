//! The config subcommands: this Mac's key and its hosts.

use std::path::Path;

use anyhow::Context as _;
use niox_config::edit::{self, Edit, NewPeer, Setting};
use niox_config::{Flavor, PublicKey, Role};

/// Printed after a change, since the config is read only at startup and
/// when niox is turned on.
pub const RESTART_HINT: &str = "turn niox off and on from its menu bar item, or restart niox-mac \
     (`niox-mac agent restart` if it runs as a LaunchAgent), to apply it";

/// This Mac's public key, creating the config with a fresh key if there's
/// none. Also returns whether it did.
pub fn pubkey(path: &Path) -> anyhow::Result<(PublicKey, bool)> {
    let loaded = niox_config::load_as(path, Flavor::Mac)?;
    Ok((loaded.config.identity.public_key, loaded.created_identity))
}

/// Adds a peer with role `host`, creating the config first if there's
/// none. The result is validated before it's written.
pub fn add_host(
    path: &Path,
    name: String,
    address: String,
    public_key: String,
) -> anyhow::Result<()> {
    edit(
        path,
        Edit::AddPeer(NewPeer {
            name,
            address,
            public_key,
            role: Role::Host,
            skip: false,
        }),
    )
}

/// Removes the peer `name`, refusing one that isn't a host.
pub fn remove_host(path: &Path, name: String) -> anyhow::Result<()> {
    let config = niox_config::read(path)?;
    match config.peer(&name) {
        Some(peer) if peer.role == Role::Host => {}
        Some(_) => anyhow::bail!("{name:?} isn't a host"),
        None => anyhow::bail!("no host named {name:?}"),
    }
    edit(path, Edit::RemovePeer { name })
}

/// Sets `[niox] enabled`, creating the config first if there's none.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // The menu bar item's.
pub fn set_enabled(path: &Path, enabled: bool) -> anyhow::Result<()> {
    edit(path, Edit::Set(Setting::NioxEnabled(Some(enabled))))
}

fn edit(path: &Path, edit: Edit) -> anyhow::Result<()> {
    niox_config::load_as(path, Flavor::Mac)?;
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let (text, _) =
        edit::apply(&text, &[edit]).with_context(|| format!("editing {}", path.display()))?;
    niox_config::write(path, &text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "uPdPZAqImydgDLX3rvL3hwvkk+qBoG/hNt7zW8i+RmU=";

    #[test]
    fn adds_and_removes_a_host_on_a_fresh_config() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("niox.toml");

        add_host(&path, "desk".into(), "192.168.1.20".into(), KEY.into())?;
        let config = niox_config::read(&path)?;
        assert_eq!(config.peers.len(), 1);
        let peer = &config.peers[0];
        assert_eq!(peer.name, "desk");
        assert_eq!(peer.role, Role::Host);
        assert_eq!(peer.public_key.to_string(), KEY);

        // The same name twice is refused, leaving the file as it was.
        let before = std::fs::read_to_string(&path)?;
        assert!(add_host(&path, "desk".into(), "10.0.0.1".into(), KEY.into()).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, before);

        remove_host(&path, "desk".into())?;
        assert!(niox_config::read(&path)?.peers.is_empty());
        assert!(remove_host(&path, "desk".into()).is_err());
        Ok(())
    }

    #[test]
    fn a_bad_key_is_refused_by_field() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("niox.toml");
        let err = add_host(&path, "desk".into(), "desk.lan".into(), "nope".into())
            .err()
            .context("expected an error")?;
        assert!(format!("{err:#}").contains("public_key"), "{err:#}");
        Ok(())
    }

    #[test]
    fn turns_niox_off_and_on() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("niox.toml");
        set_enabled(&path, false)?;
        assert!(!niox_config::read(&path)?.niox.enabled);
        set_enabled(&path, true)?;
        assert!(niox_config::read(&path)?.niox.enabled);
        Ok(())
    }

    #[test]
    fn pubkey_is_stable() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("niox.toml");
        let (first, created) = pubkey(&path)?;
        assert!(created);
        let (second, created) = pubkey(&path)?;
        assert!(!created);
        assert_eq!(first, second);
        Ok(())
    }
}
