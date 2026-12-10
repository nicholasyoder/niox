//! nioxctl: control nioxd from the command line, over its local socket.
//!
//! Using the socket takes membership in the `niox` group (or root). The
//! config commands (`peer`, `set`, `unset`) have nioxd edit its own
//! config file and apply it, so they need no access to the file.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::{Parser, Subcommand, ValueEnum};
use niox_ipc::{
    AudioMode, Client, ClientError, ConfigView, Edit, Event, PeerChanges, PeerConfig, PeerStatus,
    Role, Setting, Status, Target,
};

#[derive(Debug, Parser)]
#[command(version, about = "Control nioxd")]
struct Args {
    /// nioxd's control socket.
    #[arg(long, global = true, value_name = "PATH", default_value = niox_ipc::DEFAULT_SOCKET)]
    socket: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show where focus is and each peer's state.
    Status {
        /// Print nioxd's status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print this machine's public key, for adding it to a peer's config.
    Pubkey,
    /// Move keyboard/mouse focus to a client, or back to this machine.
    Focus {
        /// A client's name from the config, or `host` for this machine.
        target: String,
    },
    /// Have nioxd re-read its config and apply it (like `systemctl reload
    /// nioxd`), and print what changed.
    Reload,
    /// Turn niox on: start its sessions, input devices, and audio. The
    /// opposite of `off`; nioxd answers either way.
    On,
    /// Turn niox off: release the input devices, drop every peer
    /// session, and stop audio, while nioxd stays reachable to turn it
    /// back on (`nioxctl on`). Shown as `niox.enabled = false` in the
    /// config, so it stays off across restarts until turned on.
    Off,
    /// Print focus and peer changes as they happen, until interrupted.
    Watch {
        /// One JSON object per line: the status, then each event.
        #[arg(long)]
        json: bool,
    },
    /// Show the config's settings and peers (everything but the private
    /// key), as nioxd's config file has them now.
    Config {
        /// Print it as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add, change, or remove a peer in nioxd's config, and apply it.
    #[command(subcommand)]
    Peer(PeerCommand),
    /// Set a config field and apply it, e.g. `nioxctl set audio.mode
    /// follow-focus` or `nioxctl set km.hotkey 125,41`.
    Set {
        /// niox.enabled, transport.port, km.hotkey, audio.enabled,
        /// audio.mode, or audio.latency_ms.
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(Setting::FIELDS))]
        field: String,
        /// The new value: a port, comma-separated evdev key codes, true or
        /// false, always-mix or follow-focus, or milliseconds.
        value: String,
    },
    /// Remove a config field, so its default applies, and apply that.
    Unset {
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(Setting::FIELDS))]
        field: String,
    },
    /// The focus-switch hotkey.
    #[command(subcommand)]
    Hotkey(HotkeyCommand),
}

#[derive(Debug, Subcommand)]
enum HotkeyCommand {
    /// Wait for a key combination to be pressed on this machine's
    /// keyboards and print its evdev codes, e.g. `125,41`, for `nioxctl
    /// set km.hotkey`. The keys pressed go nowhere else, and the current
    /// hotkey doesn't switch focus meanwhile.
    Capture {
        /// How long to wait, in seconds (nioxd's default is 10, at most
        /// 60).
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
    },
}

#[derive(Debug, Subcommand)]
enum PeerCommand {
    /// Add a peer.
    Add {
        /// A name for the peer, unique in this config.
        name: String,
        /// Its IP address or hostname, with an optional port.
        #[arg(long)]
        address: String,
        /// Its public key (`nioxctl pubkey` on that machine).
        #[arg(long)]
        key: String,
        /// `client` if this machine drives its keyboard and mouse, `host`
        /// if it drives this machine's.
        #[arg(long)]
        role: RoleArg,
        /// Keep this client out of the hotkey's focus cycle while it stays
        /// connected.
        #[arg(long)]
        skip: bool,
    },
    /// Change some of a peer's fields.
    Set {
        /// The peer's current name.
        name: String,
        /// A new name.
        #[arg(long = "name", value_name = "NAME")]
        new_name: Option<String>,
        #[arg(long)]
        address: Option<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        role: Option<RoleArg>,
        /// Keep this client out of the hotkey's focus cycle.
        #[arg(long, conflicts_with = "no_skip")]
        skip: bool,
        /// Include this client in the hotkey's focus cycle again.
        #[arg(long, conflicts_with = "skip")]
        no_skip: bool,
    },
    /// Remove a peer.
    Remove { name: String },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RoleArg {
    Host,
    Client,
}

impl From<RoleArg> for Role {
    fn from(role: RoleArg) -> Self {
        match role {
            RoleArg::Host => Role::Host,
            RoleArg::Client => Role::Client,
        }
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        // A closed stdout (e.g. piped into `head`) isn't worth reporting.
        Err(e) if is_broken_pipe(&e) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(io::stderr(), "nioxctl: {e:#}");
            if let Some(hint) = hint(&e, &args.socket) {
                let _ = writeln!(io::stderr(), "{hint}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> anyhow::Result<()> {
    let mut client = Client::connect(&args.socket)?;
    let mut out = io::stdout().lock();
    match &args.command {
        Command::Status { json } => {
            let status = client.status()?;
            if *json {
                serde_json::to_writer_pretty(&mut out, &status)?;
                writeln!(out)?;
            } else {
                print_status(&mut out, &status)?;
            }
        }
        Command::Pubkey => writeln!(out, "{}", client.status()?.public_key)?,
        Command::Focus { target } => {
            let target = if target == "host" {
                Target::Host
            } else {
                Target::Client(target.clone())
            };
            client.focus(target)?;
        }
        Command::Reload => {
            let changes = client.reload()?;
            if changes.is_empty() {
                writeln!(out, "reloaded; nothing changed")?;
            }
            for change in changes {
                writeln!(out, "{change}")?;
            }
        }
        Command::On => {
            edit_config(
                &mut client,
                &mut out,
                Edit::Set(Setting::NioxEnabled(Some(true))),
            )?;
        }
        Command::Off => {
            edit_config(
                &mut client,
                &mut out,
                Edit::Set(Setting::NioxEnabled(Some(false))),
            )?;
        }
        Command::Watch { json } => {
            let (status, events) = client.subscribe()?;
            if *json {
                serde_json::to_writer(&mut out, &status)?;
                writeln!(out)?;
            } else {
                print_status(&mut out, &status)?;
            }
            out.flush()?;
            for event in events {
                let event = event?;
                if *json {
                    serde_json::to_writer(&mut out, &event)?;
                    writeln!(out)?;
                } else {
                    print_event(&mut out, &event)?;
                }
                out.flush()?;
            }
            bail!("nioxd closed the connection (stopped?)");
        }
        Command::Config { json } => {
            let config = client.config()?;
            if *json {
                serde_json::to_writer_pretty(&mut out, &config)?;
                writeln!(out)?;
            } else {
                print_config(&mut out, &config)?;
            }
        }
        Command::Peer(command) => {
            let edit = match command {
                PeerCommand::Add {
                    name,
                    address,
                    key,
                    role,
                    skip,
                } => Edit::AddPeer {
                    peer: PeerConfig {
                        name: name.clone(),
                        address: address.clone(),
                        public_key: key.clone(),
                        role: (*role).into(),
                        skip: *skip,
                    },
                },
                PeerCommand::Set {
                    name,
                    new_name,
                    address,
                    key,
                    role,
                    skip,
                    no_skip,
                } => {
                    let changes = PeerChanges {
                        name: new_name.clone(),
                        address: address.clone(),
                        public_key: key.clone(),
                        role: role.map(Role::from),
                        skip: if *skip {
                            Some(true)
                        } else if *no_skip {
                            Some(false)
                        } else {
                            None
                        },
                    };
                    if changes == PeerChanges::default() {
                        bail!(
                            "nothing to change; give --name, --address, --key, --role, --skip, or --no-skip"
                        );
                    }
                    Edit::SetPeer {
                        name: name.clone(),
                        changes,
                    }
                }
                PeerCommand::Remove { name } => Edit::RemovePeer { name: name.clone() },
            };
            edit_config(&mut client, &mut out, edit)?;
        }
        Command::Set { field, value } => {
            let setting = setting(field, Some(value))
                .with_context(|| format!("{field}: invalid value {value:?}"))?;
            edit_config(&mut client, &mut out, Edit::Set(setting))?;
        }
        Command::Unset { field } => {
            edit_config(&mut client, &mut out, Edit::Set(setting(field, None)?))?;
        }
        Command::Hotkey(HotkeyCommand::Capture { timeout }) => {
            let _ = writeln!(io::stderr(), "press the new hotkey on nioxd's keyboards…");
            let keys = client.capture_hotkey(timeout.map(Duration::from_secs))?;
            let codes: Vec<String> = keys.iter().map(u16::to_string).collect();
            writeln!(out, "{}", codes.join(","))?;
            if keys.len() > 2 {
                let _ = writeln!(
                    io::stderr(),
                    "nioxctl: {} keys were pressed; a hotkey has one or two",
                    keys.len()
                );
            }
        }
    }
    Ok(())
}

/// Sends one edit, made against the config as it is now, and prints what
/// applying it changed.
fn edit_config(client: &mut Client, out: &mut impl Write, edit: Edit) -> anyhow::Result<()> {
    let revision = client.config()?.revision;
    let edited = client.edit(&revision, vec![edit])?;
    if edited.changes.is_empty() {
        writeln!(out, "config edited; nothing changed")?;
    }
    for change in edited.changes {
        writeln!(out, "{change}")?;
    }
    Ok(())
}

/// The setting for `field` with `value` parsed, or removed if `None`.
fn setting(field: &str, value: Option<&str>) -> anyhow::Result<Setting> {
    fn parse<T: std::str::FromStr>(value: Option<&str>) -> anyhow::Result<Option<T>>
    where
        T::Err: std::error::Error + Send + Sync + 'static,
    {
        Ok(value.map(str::parse).transpose()?)
    }
    Ok(match field {
        "niox.enabled" => Setting::NioxEnabled(parse(value)?),
        "transport.port" => Setting::Port(parse(value)?),
        "km.hotkey" => Setting::Hotkey(
            value
                .map(|v| {
                    v.split([',', ' ', '+'])
                        .filter(|k| !k.is_empty())
                        .map(str::parse)
                        .collect::<Result<Vec<u16>, _>>()
                        .context("expected evdev key codes, e.g. 125,41")
                })
                .transpose()?,
        ),
        "audio.enabled" => Setting::AudioEnabled(parse(value)?),
        "audio.mode" => Setting::AudioMode(match value {
            None => None,
            Some("always-mix") => Some(AudioMode::AlwaysMix),
            Some("follow-focus") => Some(AudioMode::FollowFocus),
            Some(_) => bail!("expected always-mix or follow-focus"),
        }),
        "audio.latency_ms" => Setting::AudioLatencyMs(parse(value)?),
        other => bail!("unknown field {other:?}"),
    })
}

fn print_config(out: &mut impl Write, config: &ConfigView) -> io::Result<()> {
    let hotkey: Vec<String> = config.hotkey.iter().map(u16::to_string).collect();
    writeln!(out, "niox.enabled = {}", config.enabled)?;
    writeln!(out, "transport.port = {}", config.port)?;
    writeln!(out, "km.hotkey = {}", hotkey.join(","))?;
    writeln!(out, "audio.enabled = {}", config.audio.enabled)?;
    writeln!(out, "audio.mode = {}", config.audio.mode.as_str())?;
    writeln!(out, "audio.latency_ms = {}", config.audio.latency_ms)?;
    if config.peers.is_empty() {
        return writeln!(out, "peers: none configured");
    }
    writeln!(out, "peers:")?;
    let width = config.peers.iter().map(|p| p.name.len()).max().unwrap_or(0);
    let addr_width = config
        .peers
        .iter()
        .map(|p| p.address.len())
        .max()
        .unwrap_or(0);
    for p in &config.peers {
        let skip = if p.skip { "  skip" } else { "" };
        writeln!(
            out,
            "  {:width$}  {:6}  {:addr_width$}  {}{skip}",
            p.name,
            p.role.as_str(),
            p.address,
            p.public_key,
        )?;
    }
    Ok(())
}

fn print_status(out: &mut impl Write, status: &Status) -> io::Result<()> {
    writeln!(out, "nioxd {}, UDP port {}", status.version, status.port)?;
    writeln!(out, "public key: {}", status.public_key)?;
    writeln!(out, "state: {}", if status.enabled { "on" } else { "off" })?;
    match &status.focus {
        Some(focus) => writeln!(out, "focus: {}", focus_name(focus))?,
        None if !status.enabled => writeln!(out, "focus: - (niox is turned off)")?,
        None => writeln!(out, "focus: - (this machine hosts no clients)")?,
    }
    let audio = &status.audio;
    if audio.enabled {
        writeln!(
            out,
            "audio: {}, latency {}ms (applied by niox-session)",
            audio.mode.as_str(),
            audio.latency_ms
        )?;
    } else {
        writeln!(out, "audio: disabled")?;
    }
    if status.peers.is_empty() {
        return writeln!(out, "peers: none configured");
    }
    writeln!(out, "peers:")?;
    let width = status.peers.iter().map(|p| p.name.len()).max().unwrap_or(0);
    let addr_width = status
        .peers
        .iter()
        .map(|p| p.address.len())
        .max()
        .unwrap_or(0);
    for p in &status.peers {
        writeln!(
            out,
            "  {:width$}  {:6}  {:addr_width$}  {}",
            p.name,
            p.role.as_str(),
            p.address,
            peer_state(p),
        )?;
    }
    Ok(())
}

fn print_event(out: &mut impl Write, event: &Event) -> io::Result<()> {
    match event {
        Event::Focus { focus } => writeln!(out, "focus: {}", focus_name(focus)),
        Event::Peer(p) => writeln!(
            out,
            "peer {} ({}): {}",
            p.name,
            p.role.as_str(),
            peer_state(p)
        ),
        Event::Status(status) => {
            writeln!(out, "status changed:")?;
            print_status(out, status)
        }
        // Only sent to a connection that asked for audio, which watch
        // doesn't.
        Event::Audio { granted } => writeln!(out, "audio channel granted: {granted}"),
    }
}

fn focus_name(target: &Target) -> &str {
    match target {
        Target::Host => "host (this machine)",
        Target::Client(name) => name,
    }
}

fn peer_state(p: &PeerStatus) -> &'static str {
    match (p.connected, p.role, p.is_ready(), p.skip) {
        (false, Role::Client, _, true) => "disconnected, skipped",
        (false, _, _, _) => "disconnected",
        (true, Role::Client, true, false) => "connected, in focus cycle",
        (true, Role::Client, true, true) => "connected, skipped",
        (true, Role::Client, false, false) => "connected, not ready yet",
        (true, Role::Client, false, true) => "connected, not ready yet, skipped",
        (true, Role::Host, _, _) if p.focused => "connected, has focus here",
        (true, Role::Host, _, _) => "connected",
    }
}

fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        let kind = cause
            .downcast_ref::<io::Error>()
            .map(io::Error::kind)
            .or_else(|| cause.downcast_ref::<serde_json::Error>()?.io_error_kind());
        kind == Some(io::ErrorKind::BrokenPipe)
    })
}

/// A next step for errors with an obvious cause.
fn hint(e: &anyhow::Error, socket: &Path) -> Option<String> {
    let ClientError::Connect { source, .. } = e.downcast_ref::<ClientError>()? else {
        return None;
    };
    match source.kind() {
        io::ErrorKind::PermissionDenied => Some(format!(
            "using {} takes membership in the {:?} group (or root): \
             `sudo usermod -aG {} $USER`, then log in again",
            socket.display(),
            niox_ipc::GROUP,
            niox_ipc::GROUP,
        )),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            Some("is nioxd running? (`systemctl status nioxd`)".into())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(role: Role, connected: bool, ready: bool, skip: bool, focused: bool) -> PeerStatus {
        PeerStatus {
            name: "desk".into(),
            address: "10.0.0.2".into(),
            role,
            connected,
            in_focus_cycle: role == Role::Client && ready && !skip,
            ready: role == Role::Client && ready,
            skip: role == Role::Client && skip,
            focused: role == Role::Host && focused,
        }
    }

    #[test]
    fn peer_state_reports_skip_and_readiness() {
        assert_eq!(
            peer_state(&status(Role::Client, false, false, false, false)),
            "disconnected"
        );
        assert_eq!(
            peer_state(&status(Role::Client, false, false, true, false)),
            "disconnected, skipped"
        );
        assert_eq!(
            peer_state(&status(Role::Client, true, true, false, false)),
            "connected, in focus cycle"
        );
        assert_eq!(
            peer_state(&status(Role::Client, true, true, true, false)),
            "connected, skipped"
        );
        assert_eq!(
            peer_state(&status(Role::Client, true, false, false, false)),
            "connected, not ready yet"
        );
        assert_eq!(
            peer_state(&status(Role::Client, true, false, true, false)),
            "connected, not ready yet, skipped"
        );
        assert_eq!(
            peer_state(&status(Role::Host, true, false, false, true)),
            "connected, has focus here"
        );
        assert_eq!(
            peer_state(&status(Role::Host, true, false, false, false)),
            "connected"
        );
    }

    #[test]
    fn on_and_off_parse() {
        assert!(matches!(
            Args::try_parse_from(["nioxctl", "on"]).unwrap().command,
            Command::On
        ));
        assert!(matches!(
            Args::try_parse_from(["nioxctl", "off"]).unwrap().command,
            Command::Off
        ));
        assert_eq!(
            setting("niox.enabled", Some("false")).unwrap(),
            Setting::NioxEnabled(Some(false))
        );
    }

    #[test]
    fn peer_skip_flags_parse_and_conflict() {
        let parsed = Args::try_parse_from(["nioxctl", "peer", "set", "desk", "--skip"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Peer(PeerCommand::Set {
                skip: true,
                no_skip: false,
                ..
            })
        ));
        let parsed = Args::try_parse_from(["nioxctl", "peer", "set", "desk", "--no-skip"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Peer(PeerCommand::Set {
                skip: false,
                no_skip: true,
                ..
            })
        ));
        assert!(
            Args::try_parse_from(["nioxctl", "peer", "set", "desk", "--skip", "--no-skip"])
                .is_err()
        );
        let parsed = Args::try_parse_from([
            "nioxctl",
            "peer",
            "add",
            "desk",
            "--address",
            "10.0.0.2",
            "--key",
            "k",
            "--role",
            "client",
            "--skip",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Command::Peer(PeerCommand::Add { skip: true, .. })
        ));
    }
}
