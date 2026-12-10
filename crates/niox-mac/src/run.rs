//! `niox-mac run`: an accessory app (no Dock icon) whose menu bar item
//! shows and controls the transport wired to the shared client loop
//! ([`niox_km::Hosts`]), which plays each host's input as Quartz events.
//!
//! The main thread runs `NSApplication`'s run loop and owns the [`App`].
//! The transport's driver thread, the signal thread, and the panic hook
//! reach it by queueing a closure on the main queue ([`on_main`]).
//!
//! Held keys and buttons are released when a host disconnects (by the
//! client loop), when niox is turned off, on Quit, `SIGTERM` or `SIGINT`
//! and when a thread panics (by dropping each host's playback), and at
//! startup, for what a run that was killed or crashed left held.

use std::cell::RefCell;
use std::io::IsTerminal as _;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context as _;
use dispatch2::DispatchQueue;
use niox_config::{Config, Flavor, Role};
use niox_km::quartz::QuartzPlayback;
use niox_transport::{Endpoint, EndpointConfig, Event, PeerId, PeerSpec, Subsystem, Timers};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
};
use objc2_foundation::NSPoint;
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::config;
use crate::menubar::{Action, MenuBar};
use crate::status::{Host, Status};

type Hosts = niox_km::Hosts<QuartzPlayback>;

/// The Accessibility pane of System Settings.
const ACCESSIBILITY_PANE: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

/// Why the process is stopping.
#[derive(Debug, Clone, Copy)]
enum Stop {
    Quit,
    Signal(i32),
    Panic,
}

thread_local! {
    /// The app, on the main thread, while its run loop runs.
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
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
    let mtm = MainThreadMarker::new().context("not on the main thread")?;
    install_stop_handlers()?;

    if QuartzPlayback::permitted() {
        match QuartzPlayback::release_stuck() {
            Ok(0) => {}
            Ok(n) => info!(n, "released keys and buttons an earlier run left held"),
            Err(e) => warn!("releasing input an earlier run left held: {e}"),
        }
    } else {
        warn!(
            "posting input isn't permitted yet: allow {} in System Settings > Privacy & Security > Accessibility, then restart it",
            grantee()
        );
        // Lists the app there (switched off) and shows macOS's alert
        // leading to it, the first time.
        QuartzPlayback::request();
    }

    let ns_app = NSApplication::sharedApplication(mtm);
    // A menu bar item only: no Dock icon or app menu.
    ns_app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let mut app = App {
        path: path.to_owned(),
        menubar: MenuBar::new(mtm, |action| with_app(|app| app.on_action(action))),
        km: None,
        status: Status::default(),
        generation: 0,
        stop: None,
    };
    app.apply();
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    ns_app.run();

    let app = APP.with(|cell| cell.borrow_mut().take());
    let Some(mut app) = app else {
        anyhow::bail!("the app went away");
    };
    // Stop the transport first, so nothing plays after the release.
    app.stop_km();
    match app.stop {
        Some(Stop::Quit) => {
            info!("quit");
            Ok(())
        }
        Some(Stop::Signal(signal)) => {
            info!(signal, "stopped");
            Ok(())
        }
        Some(Stop::Panic) => anyhow::bail!("a thread panicked"),
        None => anyhow::bail!("the run loop stopped"),
    }
}

/// niox-mac's state, owned by the main thread.
#[derive(Debug)]
struct App {
    path: PathBuf,
    menubar: MenuBar,
    /// The transport, while niox is on and it started.
    km: Option<Km>,
    status: Status,
    /// Counts the transports started, so a stopped one's queued host
    /// changes are ignored.
    generation: u64,
    /// Set when the run loop is asked to stop.
    stop: Option<Stop>,
}

impl App {
    fn on_action(&mut self, action: Action) {
        match action {
            Action::Opening => self.show(),
            Action::Toggle => self.set_enabled(!self.status.enabled),
            Action::Settings => open(&["-t".as_ref(), self.path.as_os_str()]),
            Action::Accessibility => open(&[ACCESSIBILITY_PANE.as_ref()]),
            Action::Quit => self.stop(Stop::Quit),
        }
    }

    /// Turns niox off or on, as `[niox] enabled` in the config, and
    /// applies the config.
    fn set_enabled(&mut self, enabled: bool) {
        info!("turning niox {}", if enabled { "on" } else { "off" });
        if let Err(e) = config::set_enabled(&self.path, enabled) {
            error!("{e:#}");
            self.status.error = Some(format!("{e:#}"));
            self.show();
            return;
        }
        self.apply();
    }

    /// Reads the config and starts the transport if niox is on, stopping
    /// the one running first. A config that can't be read, or a transport
    /// that can't start, shows in the menu.
    fn apply(&mut self) {
        self.stop_km();
        self.status = Status {
            enabled: true,
            ..Status::default()
        };
        match self.start_km() {
            Ok(()) => {}
            Err(e) => {
                error!("{e:#}");
                self.status.error = Some(format!("{e:#}"));
            }
        }
        self.show();
    }

    fn start_km(&mut self) -> anyhow::Result<()> {
        let loaded = niox_config::load_as(&self.path, Flavor::Mac).context("loading config")?;
        let config = loaded.config;
        if loaded.created_identity {
            info!(
                path = %self.path.display(),
                public_key = %config.identity.public_key,
                "generated a new identity keypair; add this Mac to the host as a client with this public key"
            );
        }
        self.status.enabled = config.niox.enabled;
        if !config.niox.enabled {
            info!("niox is off ([niox] enabled = false)");
            return Ok(());
        }
        let specs = host_peers(&config);
        if specs.is_empty() {
            warn!("no host configured; add one with `niox-mac add-host`");
        }
        self.status.hosts = specs.iter().map(|s| Host::new(&s.name)).collect();
        self.generation += 1;
        let km = Km::start(&config, specs, self.generation)?;
        info!(
            addr = %km.endpoint.local_addr(),
            hosts = %hosts_list(&config),
            "listening"
        );
        self.km = Some(km);
        Ok(())
    }

    /// Stops the transport, if running, and releases everything held.
    fn stop_km(&mut self) {
        if let Some(km) = self.km.take() {
            km.stop();
        }
    }

    /// A host's session or focus changed, in transport `generation`.
    fn host_changed(&mut self, generation: u64, peer: PeerId, connected: bool, focused: bool) {
        if generation != self.generation || self.km.is_none() {
            return;
        }
        if let Some(host) = self.status.hosts.get_mut(peer.index()) {
            host.connected = connected;
            host.focused = focused;
            self.show();
        }
    }

    fn show(&self) {
        self.menubar.show(&self.status, QuartzPlayback::permitted());
    }

    /// Stops the run loop; `run_logged` carries on from there.
    fn stop(&mut self, why: Stop) {
        if self.stop.is_some() {
            return;
        }
        self.stop = Some(why);
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let ns_app = NSApplication::sharedApplication(mtm);
        ns_app.stop(None);
        // stop: takes effect once the run loop handles an event, and one
        // queued from a dispatched block or menu action isn't one: post
        // an empty event to wake it.
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        );
        if let Some(event) = event {
            ns_app.postEvent_atStart(&event, false);
        }
    }
}

/// A running transport and the hosts it plays.
#[derive(Debug)]
struct Km {
    endpoint: Endpoint,
    hosts: Arc<Mutex<Hosts>>,
}

impl Km {
    fn start(config: &Config, specs: Vec<PeerSpec>, generation: u64) -> anyhow::Result<Self> {
        let ids: Vec<PeerId> = (0..specs.len()).map(PeerId::new).collect();
        let hosts = Arc::new(Mutex::new(Hosts::default()));
        lock(&hosts).set(ids);

        let socket = Endpoint::bind(config.transport.port)
            .with_context(|| format!("binding UDP port {}", config.transport.port))?;
        // Each host's (connected, focused), as last shown.
        let mut shown = vec![(false, false); specs.len()];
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
                    let (peer, connected) = match event {
                        Event::Up(peer) => (peer, Some(true)),
                        Event::Down(peer) => (peer, Some(false)),
                        Event::Data {
                            peer, subsystem, ..
                        } => {
                            if subsystem != Subsystem::Km {
                                return;
                            }
                            (peer, None)
                        }
                    };
                    let mut hosts = lock(&hosts);
                    hosts.on_event(handle, event);
                    let Some(last) = shown.get_mut(peer.index()) else {
                        return;
                    };
                    let connected = connected.unwrap_or(last.0);
                    let now = (connected, connected && hosts.is_focused(peer));
                    if now != *last {
                        *last = now;
                        on_main(move |app| app.host_changed(generation, peer, now.0, now.1));
                    }
                }
            },
        )
        .context("starting the transport")?;
        Ok(Self { endpoint, hosts })
    }

    /// Stops the transport, then releases everything held (by dropping
    /// every host's playback), so nothing plays after the release.
    fn stop(self) {
        drop(self.endpoint);
        lock(&self.hosts).set([]);
    }
}

/// Runs `f` on the main thread, with the app, once the run loop gets to
/// it. Dropped if the app is gone or busy.
fn on_main(f: impl FnOnce(&mut App) + Send + 'static) {
    DispatchQueue::main().exec_async(move || with_app(f));
}

/// Runs `f` with the app, on the main thread. A panic in `f` stops the
/// app (through the panic hook) rather than unwinding into AppKit.
fn with_app(f: impl FnOnce(&mut App)) {
    APP.with(|cell| {
        let Ok(mut app) = cell.try_borrow_mut() else {
            debug!("the app is busy; dropping a callback");
            return;
        };
        if let Some(app) = app.as_mut() {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| f(app)));
        }
    });
}

/// Stops the app on `SIGTERM` or `SIGINT`, or when any thread panics
/// (after the panic is logged).
fn install_stop_handlers() -> anyhow::Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM]).context("installing signal handlers")?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            if let Some(signal) = signals.forever().next() {
                on_main(move |app| app.stop(Stop::Signal(signal)));
            }
        })
        .context("spawning the signal thread")?;
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        error!("{info}");
        default(info);
        on_main(|app| app.stop(Stop::Panic));
    }));
    Ok(())
}

/// Runs `open` with `args`, without waiting on the main thread.
fn open(args: &[&std::ffi::OsStr]) {
    let mut command = Command::new("open");
    command.args(args);
    match command.spawn() {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("open".into())
                .spawn(move || match child.wait() {
                    Ok(status) if !status.success() => warn!("open failed: {status}"),
                    Ok(_) => {}
                    Err(e) => warn!("waiting for open: {e}"),
                });
        }
        Err(e) => warn!("running open: {e}"),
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

/// What to allow in the Accessibility pane: niox.app, or the binary when
/// it isn't run from the app.
fn grantee() -> String {
    let Ok(exe) = std::env::current_exe() else {
        return "niox-mac".into();
    };
    crate::agent::app_bundle(&exe)
        .unwrap_or(&exe)
        .display()
        .to_string()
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
