//! nioxd: niox's privileged system service. See ARCHITECTURE.md.
//!
//! It loads its config (generating the identity keypair on first run),
//! joins the transport, and runs keyboard/mouse for every configured peer:
//! as the host for peers with role `client` (grabbing the local keyboards
//! and mice and sending them to the focused client), and as a client of
//! peers with role `host` (playing what they send into a virtual device).
//! It needs no user session, so it works at the login screen.
//!
//! It also serves the local control socket (`/run/niox/niox.sock`), which
//! reports focus and peer status and takes control requests from nioxctl,
//! and relays audio between the transport and the niox-session holding
//! the audio channel.
//!
//! `SIGHUP` (`systemctl reload nioxd`) or `nioxctl reload` re-reads the
//! config and applies it without a restart. An invalid config, including
//! one without `[identity]`, is refused and the running one kept: only
//! startup generates an identity.
//!
//! Front ends change the config by sending edits on the control socket
//! (`nioxctl peer add`, `nioxctl set`): nioxd edits the file itself and
//! reloads it ([`edit`]).

mod audio;
mod edit;
mod km;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use anyhow::{Context as _, bail};
use clap::Parser;
use niox_config::Config;
use niox_ipc::{self as ipc, Publisher, Server};
use niox_km::device::Stop;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

#[derive(Debug, Parser)]
#[command(version, about = "niox privileged system service")]
struct Args {
    /// Config file to use instead of /etc/niox/niox.toml, e.g. to run
    /// unprivileged against a local file during development.
    #[arg(long, value_name = "PATH", default_value = niox_config::DEFAULT_PATH)]
    config: PathBuf,

    /// Control socket to listen on instead of /run/niox/niox.sock.
    #[arg(long, value_name = "PATH", default_value = niox_ipc::DEFAULT_SOCKET)]
    socket: PathBuf,
}

fn main() -> ExitCode {
    init_logging();
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> anyhow::Result<()> {
    let loaded = niox_config::load(&args.config).context("loading config")?;
    if loaded.created_identity {
        info!(path = %args.config.display(), "generated a new identity keypair");
    }
    log_config(&args.config, &loaded.config);

    // One shutdown signal for everything: a signal, any worker thread
    // panicking, or a reload that can't be applied triggers it.
    let stop = Stop::new().context("creating the stop signal")?;
    let _stop_on_exit = stop.guard();
    let signaled = Arc::new(AtomicBool::new(false));
    let mut signals =
        Signals::new([SIGINT, SIGTERM, SIGHUP]).context("installing signal handlers")?;

    let publisher = Publisher::new(km::status(&loaded.config, None));
    let relay = Arc::new(audio::Relay::default());
    let daemon = Arc::new(Daemon {
        config: edit::ConfigFile::new(&args.config),
        reloading: Mutex::new(()),
        km: km::Km::start(loaded.config, &stop, &publisher, &relay)?,
        relay,
    });
    {
        let (stop, signaled, daemon) = (stop.clone(), Arc::clone(&signaled), Arc::clone(&daemon));
        thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                for sig in signals.forever() {
                    if sig == SIGHUP {
                        info!("SIGHUP: reloading the config");
                        // Errors are logged by reload.
                        let _ = daemon.reload();
                        continue;
                    }
                    info!(signal = sig, "stopping");
                    signaled.store(true, Ordering::SeqCst);
                    stop.trigger();
                    return;
                }
            })
            .context("spawning the signal thread")?;
    }

    // KM never depends on the control socket: if it can't be served,
    // say so and carry on.
    let control = Control(Arc::clone(&daemon));
    let control = match Server::start(&args.socket, socket_group(), publisher, control) {
        Ok(server) => {
            info!(path = %args.socket.display(), "control socket listening");
            Some(server)
        }
        Err(e) => {
            error!(
                "{:#}",
                anyhow::Error::from(e).context("control socket unavailable (nioxctl won't work)")
            );
            None
        }
    };
    info!("running");
    stop.wait();
    drop(control);
    daemon.relay.shutdown();
    daemon.km.shutdown();

    if !signaled.load(Ordering::SeqCst) {
        bail!("a worker thread failed, or a reload couldn't be applied; exiting");
    }
    info!("stopped");
    Ok(())
}

/// What signals and control requests act on.
#[derive(Debug)]
struct Daemon {
    config: edit::ConfigFile,
    /// Held for a whole reload or edit, so a `SIGHUP`, a `nioxctl
    /// reload`, and edits at once apply in the order they read the file.
    reloading: Mutex<()>,
    km: km::Km,
    relay: Arc<audio::Relay>,
}

impl Daemon {
    /// Re-reads the config and applies it. An invalid config changes
    /// nothing, and neither does one without `[identity]`: reloading
    /// never writes the file or generates a keypair.
    fn reload(&self) -> anyhow::Result<Vec<String>> {
        let _reloading = self
            .reloading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let config = match niox_config::read(self.config.path()) {
            Ok(config) => config,
            Err(e) => {
                let e =
                    anyhow::Error::from(e).context("reload refused; keeping the running config");
                warn!("{e:#}");
                return Err(e);
            }
        };
        self.apply(config)
    }

    /// Applies an edit from the control socket (see [`edit`]) and reloads
    /// the result.
    fn edit(
        &self,
        uid: Option<u32>,
        revision: &str,
        edits: &[ipc::Edit],
    ) -> Result<ipc::Edited, ipc::Refusal> {
        let _reloading = self
            .reloading
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let result = self.config.edit(revision, edits, |config| {
            info!(
                uid,
                edits = edits.len(),
                "config edited over the control socket"
            );
            self.apply(config)
        });
        if let Err(refusal) = &result {
            info!(uid, "config edit refused: {}", refusal.message);
        }
        result
    }

    /// Applies a config just read, with `reloading` held.
    fn apply(&self, config: Config) -> anyhow::Result<Vec<String>> {
        let changes = self.km.reload(config)?;
        if changes.is_empty() {
            info!("config reloaded; nothing changed");
        }
        for change in &changes {
            info!("config reloaded: {change}");
        }
        Ok(changes)
    }
}

/// Serves control requests (e.g. `nioxctl focus`).
#[derive(Debug)]
struct Control(Arc<Daemon>);

impl ipc::Handler for Control {
    fn focus(&self, target: &ipc::Target) -> Result<(), String> {
        self.0.km.focus(target)
    }

    fn reload(&self) -> Result<Vec<String>, String> {
        self.0.reload().map_err(|e| format!("{e:#}"))
    }

    fn config(&self) -> Result<ipc::ConfigView, ipc::Refusal> {
        self.0.config.view()
    }

    fn edit(
        &self,
        uid: Option<u32>,
        revision: &str,
        edits: &[ipc::Edit],
    ) -> Result<ipc::Edited, ipc::Refusal> {
        self.0.edit(uid, revision, edits)
    }

    fn capture_hotkey(&self) -> Result<ipc::Capture, String> {
        self.0.km.capture_hotkey()
    }

    fn audio_channel(&self, channel: Option<ipc::AudioChannel>) {
        self.0.relay.set_channel(channel);
    }
}

fn log_config(path: &std::path::Path, config: &Config) {
    info!(
        path = %path.display(),
        public_key = %config.identity.public_key,
        enabled = config.niox.enabled,
        port = config.transport.port,
        peers = config.peers.len(),
        "config loaded"
    );
    for peer in &config.peers {
        info!(
            name = %peer.name,
            address = %peer.address,
            role = peer.role.as_str(),
            skip = peer.skip,
            public_key = %peer.public_key,
            "peer"
        );
    }
    if config.peers.is_empty() {
        warn!("no peers configured; nothing to do until some are added");
    }
}

/// The group the control socket is shared with: `niox` if it exists,
/// otherwise nobody but root.
fn socket_group() -> Option<u32> {
    match niox_ipc::lookup_group(niox_ipc::GROUP) {
        Ok(Some(gid)) => Some(gid),
        Ok(None) => {
            warn!(
                "no {:?} group; the control socket is limited to its owner (root under systemd)",
                niox_ipc::GROUP
            );
            None
        }
        Err(e) => {
            warn!(
                "looking up the {:?} group: {e}; the control socket is limited to its owner (root under systemd)",
                niox_ipc::GROUP
            );
            None
        }
    }
}

/// Logs to the journal when running under systemd (which sets
/// `JOURNAL_STREAM`), otherwise to stderr. `RUST_LOG` overrides the
/// default `info` level.
fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let registry = tracing_subscriber::registry().with(filter);

    if std::env::var_os("JOURNAL_STREAM").is_some()
        && let Ok(journald) = tracing_journald::layer()
    {
        registry.with(journald).init();
        return;
    }
    registry
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();
}
