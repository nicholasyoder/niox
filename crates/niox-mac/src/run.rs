//! `niox-mac run`: the transport wired to the shared client loop
//! ([`niox_km::Hosts`]), playing each host's input as Quartz events.
//!
//! Held keys and buttons are released when a host disconnects (by the
//! client loop), on `SIGTERM` or `SIGINT` and when a thread panics (by
//! dropping each host's playback), and at startup, for what a run that
//! was killed or crashed left held.

use std::io::IsTerminal as _;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context as _;
use niox_config::{Config, Flavor, Role};
use niox_km::quartz::QuartzPlayback;
use niox_transport::{Endpoint, EndpointConfig, Event, PeerId, PeerSpec, Subsystem, Timers};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

type Hosts = niox_km::Hosts<QuartzPlayback>;

/// Why the process is stopping.
enum Stop {
    Signal(i32),
    Panic,
}

pub fn run(path: &Path) -> anyhow::Result<()> {
    init_logging();
    let result = run_logged(path);
    if let Err(e) = &result {
        error!("{e:#}");
    }
    result
}

fn run_logged(path: &Path) -> anyhow::Result<()> {
    let stop = stop_channel()?;

    let loaded = niox_config::load_as(path, Flavor::Mac).context("loading config")?;
    let config = loaded.config;
    if loaded.created_identity {
        info!(
            path = %path.display(),
            public_key = %config.identity.public_key,
            "generated a new identity keypair; add this Mac to the host as a client with this public key"
        );
    }

    if QuartzPlayback::permitted() {
        match QuartzPlayback::release_stuck() {
            Ok(0) => {}
            Ok(n) => info!(n, "released keys and buttons an earlier run left held"),
            Err(e) => warn!("releasing input an earlier run left held: {e}"),
        }
    } else {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "niox-mac".into());
        warn!(
            "posting input isn't permitted yet: add {exe} in System Settings > Privacy & Security > Accessibility"
        );
    }

    if !config.niox.enabled {
        info!("niox is off ([niox] enabled = false); waiting to be stopped");
        return finish(stop.recv(), None);
    }

    let specs = host_peers(&config);
    if specs.is_empty() {
        warn!("no host configured; add one with `niox-mac add-host`");
    }
    let ids: Vec<PeerId> = (0..specs.len()).map(PeerId::new).collect();
    let hosts = Arc::new(Mutex::new(Hosts::default()));
    lock(&hosts).set(ids);

    let socket = Endpoint::bind(config.transport.port)
        .with_context(|| format!("binding UDP port {}", config.transport.port))?;
    let endpoint = Endpoint::start(
        socket,
        EndpointConfig {
            private_key: config.identity.private_key.clone(),
            peers: specs,
            timers: Timers::default(),
        },
        {
            let hosts = Arc::clone(&hosts);
            move |handle, event| {
                if let Event::Data { subsystem, .. } = event
                    && subsystem != Subsystem::Km
                {
                    return;
                }
                lock(&hosts).on_event(handle, event);
            }
        },
    )
    .context("starting the transport")?;
    info!(
        addr = %endpoint.local_addr(),
        hosts = %hosts_list(&config),
        "listening"
    );

    let why = stop.recv();
    // Stop the transport first, so nothing plays after the release.
    drop(endpoint);
    finish(why, Some(&hosts))
}

/// Releases everything held (by dropping every host's playback) and
/// reports why the process stopped.
fn finish(why: Result<Stop, mpsc::RecvError>, hosts: Option<&Mutex<Hosts>>) -> anyhow::Result<()> {
    if let Some(hosts) = hosts {
        lock(hosts).set([]);
    }
    match why {
        Ok(Stop::Signal(signal)) => {
            info!(signal, "stopped");
            Ok(())
        }
        Ok(Stop::Panic) => anyhow::bail!("a thread panicked"),
        Err(mpsc::RecvError) => anyhow::bail!("the signal thread exited"),
    }
}

/// The configured hosts as transport peers, in config order. Peers with
/// role `client` are left out: a Mac can't be a host.
fn host_peers(config: &Config) -> Vec<PeerSpec> {
    let mut specs = Vec::new();
    for peer in &config.peers {
        if peer.role == Role::Host {
            specs.push(PeerSpec {
                name: peer.name.clone(),
                public_key: peer.public_key,
                address: peer.address.clone(),
            });
        } else {
            warn!(peer = %peer.name, "ignoring a peer with role \"client\": a Mac can only be a client");
        }
    }
    specs
}

fn hosts_list(config: &Config) -> String {
    let names: Vec<&str> = config
        .peers
        .iter()
        .filter(|p| p.role == Role::Host)
        .map(|p| p.name.as_str())
        .collect();
    names.join(", ")
}

/// A channel that receives a [`Stop`] on `SIGTERM` or `SIGINT`, or when
/// any thread panics (after the panic is logged).
fn stop_channel() -> anyhow::Result<mpsc::Receiver<Stop>> {
    let (tx, rx) = mpsc::channel();
    let mut signals = Signals::new([SIGINT, SIGTERM]).context("installing signal handlers")?;
    {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                if let Some(signal) = signals.forever().next() {
                    let _ = tx.send(Stop::Signal(signal));
                }
            })
            .context("spawning the signal thread")?;
    }
    let tx = Mutex::new(tx);
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        error!("{info}");
        default(info);
        let _ = lock(&tx).send(Stop::Panic);
    }));
    Ok(rx)
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        // Plain text in the LaunchAgent's log file.
        .with_ansi(std::io::stderr().is_terminal())
        .init();
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A thread that panicked while holding the lock has already stopped
    // the process; the state is still consistent enough to release keys.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
