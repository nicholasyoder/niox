//! The host side: grab the local keyboards and mice (including ones
//! plugged in later), run the hotkey and focus logic, and send frames to
//! the focused client (or play them on this machine's own passthrough
//! device).

use std::collections::BTreeMap;
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use niox_config::Hotkey;
use niox_ipc::{self as ipc, Publisher};
use niox_km::device::{
    Capture, CaptureEnd, InputDevice, Monitor, MonitorEvent, PhysicalDevice, Stop, VirtualDevice,
    classify, discover, discover_companions,
};
use niox_km::{
    Capabilities, DeviceClass, HostKm, HostOutput, MAX_ABSOLUTE, Message, Target, Unavailable,
    class_for,
};
use niox_transport::{Event, Handle, PeerId};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::eventfd::{EfdFlags, EventFd};
use tracing::{debug, error, info, warn};

use super::{lock, send};

/// How long to wait for held keys to be released before grabbing a device.
const SETTLE: Duration = Duration::from_secs(2);

/// What the capture threads, the timer thread, and the transport handler
/// share. Each locks it for one step and carries out the outputs before
/// unlocking, so frames reach each client in the order they were
/// sequenced.
#[derive(Debug)]
pub struct State {
    km: HostKm<PeerId>,
    /// Play input on this machine while it has focus, one per device
    /// class. A class has none while it has no devices to capture.
    local: BTreeMap<DeviceClass, VirtualDevice>,
    out: Vec<HostOutput<PeerId>>,
    buf: Vec<u8>,
    publisher: Publisher,
    timer: Timer,
    /// Control requests waiting on the hotkey capture, by id.
    captures: Vec<(u64, SyncSender<Vec<u16>>)>,
    next_capture: u64,
}

/// How a step tells the timer thread its deadline moved earlier. The
/// thread sleeps until `due` (forever if `None`) or the eventfd is
/// written.
#[derive(Debug)]
struct Timer {
    due: Option<Instant>,
    wake: Arc<EventFd>,
}

impl State {
    /// Runs `step` on the KM state, then carries out what it produced.
    fn step(
        &mut self,
        handle: &Handle,
        step: impl FnOnce(&mut HostKm<PeerId>, &mut Vec<HostOutput<PeerId>>),
    ) {
        step(&mut self.km, &mut self.out);
        let mut out = std::mem::take(&mut self.out);
        for output in out.drain(..) {
            match output {
                HostOutput::Local { class, events } => {
                    if let Some(local) = self.local.get_mut(&class)
                        && let Err(e) = local.play(&events)
                    {
                        warn!("{:#}", anyhow::Error::from(e));
                    }
                }
                HostOutput::Send { peer, message } => {
                    send(handle, &mut self.buf, peer, &message);
                }
                HostOutput::Focus(target) => {
                    let target = ipc_target(handle, target);
                    match &target {
                        ipc::Target::Host => info!(focus = "host", "focus moved"),
                        ipc::Target::Client(name) => info!(focus = name, "focus moved"),
                    }
                    self.publisher.update(|s| s.focus = Some(target));
                }
                HostOutput::HotkeyCaptured(keys) => {
                    info!(?keys, "hotkey captured");
                    for (_, tx) in self.captures.drain(..) {
                        // Room for one, and only ever sent one.
                        let _ = tx.try_send(keys.clone());
                    }
                }
            }
        }
        self.out = out;
        if let Some(due) = self.km.next_deadline()
            && self.timer.due.is_none_or(|t| due < t)
        {
            self.timer.due = Some(due);
            // Only fails if the counter would overflow, which leaves it
            // readable anyway.
            let _ = self.timer.wake.write(1);
        }
    }

    /// Grows the capabilities of the device class a newly captured device
    /// belongs in, sent to clients and used for that class's passthrough
    /// device, to cover it. They never shrink, so a device unplugged and
    /// plugged back in changes nothing. Returns the device's class, or
    /// `None` if it can't be used.
    ///
    /// The new passthrough device is built, and the old one destroyed,
    /// without the lock held, since every capture thread needs it for each
    /// frame: destroying a uinput device waits on the kernel tearing it
    /// down (around 15 ms on a test VM), and creating one is a round trip
    /// too. Only the devices thread changes the capabilities, so they
    /// can't change while it's unlocked.
    fn add_capabilities(
        state: &Mutex<Self>,
        handle: &Handle,
        caps: &Capabilities,
    ) -> Option<DeviceClass> {
        let (class, union) = {
            let s = lock(state);
            let classes = s.km.capabilities();
            let Some(class) = class_for(classes, caps) else {
                error!(
                    "can't use a new input device: all {MAX_ABSOLUTE} absolute devices are taken"
                );
                return None;
            };
            let have = classes.get(&class);
            let mut union = have.cloned().unwrap_or_default();
            union.union_with(caps);
            if have == Some(&union) {
                return Some(class);
            }
            (class, union)
        };
        let dev = VirtualDevice::create(class, &union)
            .map_err(|e| {
                warn!(
                    "{:#}",
                    anyhow::Error::from(e)
                        .context(format!("recreating the passthrough {class} device"))
                );
            })
            .ok();
        let mut s = lock(state);
        let mut result = Ok(());
        s.step(handle, |km, out| {
            result = km.set_capabilities(class, union, Instant::now(), out);
        });
        if let Err(e) = result {
            drop(s);
            error!(
                "{:#}",
                anyhow::Error::from(e).context("can't use a new input device")
            );
            return None;
        }
        let old = dev.and_then(|dev| {
            // Destroying the old device releases anything held on it.
            s.km.local_device_replaced(class);
            s.local.insert(class, dev)
        });
        drop(s);
        drop(old);
        info!(%class, "input capabilities grew; updating clients");
        Some(class)
    }

    pub fn is_ready(&self, peer: PeerId) -> bool {
        self.km.ready_clients().any(|p| p == peer)
    }

    pub fn in_focus_cycle(&self, peer: PeerId) -> bool {
        self.km.in_focus_cycle(peer)
    }

    pub fn is_skipped(&self, peer: PeerId) -> bool {
        self.km.is_skipped(peer)
    }
}

/// One configured client, as [`Host::set_clients`] takes it.
#[derive(Debug, Clone, Copy)]
pub struct ClientTarget {
    pub peer: PeerId,
    pub up: bool,
    pub skip: bool,
}

fn ipc_target(handle: &Handle, target: Target<PeerId>) -> ipc::Target {
    match target {
        Target::Host => ipc::Target::Host,
        Target::Client(peer) => ipc::Target::Client(handle.peer_name(peer).to_string()),
    }
}

/// Handles a transport event for a peer whose role is `client`.
pub fn on_event(state: &Mutex<State>, handle: &Handle, event: Event<'_>) {
    let mut s = lock(state);
    match event {
        Event::Up(peer) => s.step(handle, |km, out| km.peer_up(peer, Instant::now(), out)),
        Event::Down(peer) => {
            let was_ready = s.is_ready(peer);
            let was_skipped = s.is_skipped(peer);
            s.step(handle, |km, out| km.peer_down(peer, Instant::now(), out));
            if was_ready {
                let message = if was_skipped {
                    "skipped client disconnected"
                } else {
                    "client left the focus cycle"
                };
                info!(client = %handle.peer_name(peer), "{message}");
            }
        }
        Event::Data { peer, body, .. } => {
            let message = match Message::decode(body) {
                Ok(m) => m,
                Err(e) => {
                    debug!(peer = %handle.peer_name(peer), "dropped a KM message: {e}");
                    return;
                }
            };
            let was_ready = s.is_ready(peer);
            if let Err(e) = s.km.on_message(peer, &message) {
                debug!(peer = %handle.peer_name(peer), ?message, "{e}");
            }
            if !was_ready && s.is_ready(peer) {
                let message = if s.is_skipped(peer) {
                    "client ready (skipped in focus cycle)"
                } else {
                    "client joined the focus cycle"
                };
                info!(client = %handle.peer_name(peer), "{message}");
            }
        }
    }
}

/// The host side's devices and threads.
#[derive(Debug)]
pub struct Host {
    state: Arc<Mutex<State>>,
    /// The hot-plug monitor (if it could be opened) and the devices found
    /// at startup, until [`Host::start`] hands them to the devices thread.
    startup: Option<(Option<Monitor>, Vec<InputDevice>)>,
    handle: Option<Handle>,
    /// Stops this host side's threads, independently of the rest of
    /// nioxd (e.g. when a reload leaves no clients).
    stop: Stop,
    threads: Vec<(String, JoinHandle<()>)>,
}

impl Host {
    /// Finds the local keyboards and mice and creates the passthrough
    /// device, without grabbing anything yet. Having none is fine: they're
    /// picked up when plugged in. There are no clients until
    /// [`Host::set_clients`].
    pub fn new(hotkey: Hotkey, publisher: Publisher) -> anyhow::Result<Self> {
        // Watch before scanning, so nothing plugged in between is missed.
        let monitor = match Monitor::open() {
            Ok(m) => Some(m),
            Err(e) => {
                error!("can't watch for input devices being plugged in: {e}");
                None
            }
        };
        let devices = discover().context("discovering input devices")?;
        if devices.is_empty() {
            warn!(
                "this machine hosts clients but has no keyboard or mouse yet \
                 (is nioxd root?); waiting for one to be plugged in"
            );
        }
        for dev in &devices {
            info!(path = %dev.path().display(), name = dev.name(), "found input device");
        }
        let classes = classify(&devices);
        let mut local = BTreeMap::new();
        for (&class, caps) in &classes {
            let dev = VirtualDevice::create(class, caps)
                .with_context(|| format!("creating the passthrough {class} device"))?;
            local.insert(class, dev);
        }
        let km = HostKm::new(hotkey, [], classes)?;
        let wake = EventFd::from_flags(EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK)
            .context("creating the KM timer's eventfd")?;
        Ok(Self {
            state: Arc::new(Mutex::new(State {
                km,
                local,
                out: Vec::new(),
                buf: Vec::new(),
                publisher,
                timer: Timer {
                    due: None,
                    wake: Arc::new(wake),
                },
                captures: Vec::new(),
                next_capture: 0,
            })),
            startup: Some((monitor, devices)),
            handle: None,
            stop: Stop::new().context("creating the host's stop signal")?,
            threads: Vec::new(),
        })
    }

    pub fn state(&self) -> Arc<Mutex<State>> {
        Arc::clone(&self.state)
    }

    /// Replaces the clients, in focus-cycling order, with whether each
    /// one's session is up and whether it's skipped (see
    /// [`HostKm::set_clients`]).
    pub fn set_clients(&self, handle: &Handle, clients: Vec<ClientTarget>) {
        lock(&self.state).step(handle, |km, out| {
            km.set_clients(clients.iter().map(|c| (c.peer, c.up)), Instant::now(), out);
            for c in &clients {
                km.set_skipped(c.peer, c.skip);
            }
        });
    }

    pub fn set_hotkey(&self, hotkey: Hotkey) {
        lock(&self.state).km.set_hotkey(hotkey);
    }

    /// Starts a hotkey capture for a control request, or joins the one
    /// running. Dropping the result stops waiting, and once nobody waits,
    /// the capture is cancelled.
    pub fn capture_hotkey(&self) -> ipc::Capture {
        let (tx, rx) = sync_channel(1);
        let id = {
            let mut s = lock(&self.state);
            let id = s.next_capture;
            s.next_capture += 1;
            s.captures.push((id, tx));
            if !s.km.is_capturing_hotkey() {
                info!("capturing the next key combination pressed");
            }
            s.km.start_hotkey_capture();
            id
        };
        let state = Arc::downgrade(&self.state);
        ipc::Capture::new(rx, move || {
            let Some(state) = state.upgrade() else { return };
            let mut s = lock(&state);
            s.captures.retain(|&(i, _)| i != id);
            if s.captures.is_empty() && s.km.is_capturing_hotkey() {
                s.km.cancel_hotkey_capture();
                info!("hotkey capture cancelled");
            }
        })
    }

    /// Moves focus on a control request. Errors are for the requester.
    pub fn set_focus(&self, handle: &Handle, target: Target<PeerId>) -> Result<(), Unavailable> {
        let mut result = Ok(());
        lock(&self.state).step(handle, |km, out| {
            result = km.set_focus(target, Instant::now(), out)
        });
        result
    }

    pub fn focus(&self, handle: &Handle) -> ipc::Target {
        ipc_target(handle, lock(&self.state).km.focus())
    }

    pub fn is_ready(&self, peer: PeerId) -> bool {
        lock(&self.state).is_ready(peer)
    }

    /// Starts the devices thread, which grabs every device on its own
    /// capture thread and picks up devices plugged in later, and the timer
    /// thread that resends unacknowledged capabilities. They run until
    /// [`Host::shutdown`]; if one panics, it triggers `fatal`.
    pub fn start(&mut self, handle: Handle, fatal: &Stop) -> anyhow::Result<()> {
        let (monitor, initial) = self.startup.take().unwrap_or_default();
        let stop = &self.stop;
        let devices = Devices {
            state: Arc::clone(&self.state),
            handle: handle.clone(),
            stop: stop.clone(),
            fatal: fatal.clone(),
            captures: Vec::new(),
        };
        let thread = thread::Builder::new()
            .name("km devices".into())
            .spawn(move || devices.run(monitor, initial))
            .context("spawning the KM devices thread")?;
        self.threads.push(("km devices".into(), thread));

        let (state, timer_handle) = (Arc::clone(&self.state), handle.clone());
        let (stop, fatal) = (stop.clone(), fatal.clone());
        let thread = thread::Builder::new()
            .name("km timers".into())
            .spawn(move || timers(&state, &timer_handle, &stop, &fatal))
            .context("spawning the KM timer thread")?;
        self.threads.push(("km timers".into(), thread));
        self.handle = Some(handle);
        Ok(())
    }

    /// Stops and joins every thread (releasing the grabs), then releases
    /// whatever is held on the focused client.
    pub fn shutdown(self) {
        self.stop.trigger();
        for (name, thread) in self.threads {
            if thread.join().is_err() {
                error!("{name} panicked");
            }
        }
        if let Some(handle) = &self.handle {
            let mut s = lock(&self.state);
            s.step(handle, |km, out| {
                // Focus on the host is always available.
                let _ = km.set_focus(Target::Host, Instant::now(), out);
            });
        }
    }
}

/// The devices thread: starts a capture thread per keyboard or mouse (and
/// each companion node of one), at startup and whenever one is plugged in,
/// and joins them all on stop.
#[derive(Debug)]
struct Devices {
    state: Arc<Mutex<State>>,
    handle: Handle,
    stop: Stop,
    fatal: Stop,
    captures: Vec<CaptureThread>,
}

#[derive(Debug)]
struct CaptureThread {
    /// The device node, until the device is removed. The node's name can
    /// then be reused by a new device while this thread is still
    /// finishing.
    path: Option<PathBuf>,
    /// The physical device it's part of, if known: its companion nodes
    /// are captured with it.
    physical: Option<PhysicalDevice>,
    thread: JoinHandle<()>,
}

impl Devices {
    fn run(mut self, monitor: Option<Monitor>, initial: Vec<InputDevice>) {
        let _fatal_on_panic = self.fatal.panic_guard();
        for dev in initial {
            self.add(dev);
        }
        if let Some(mut monitor) = monitor
            && let Err(e) = self.watch(&mut monitor)
        {
            error!("stopped watching for input devices being plugged in: {e:#}");
        }
        self.stop.wait();
        for c in self.captures {
            if c.thread.join().is_err() {
                error!("a capture thread panicked");
            }
        }
    }

    /// Handles plug and unplug events until `stop` triggers.
    fn watch(&mut self, monitor: &mut Monitor) -> anyhow::Result<()> {
        loop {
            let mut fds = [
                PollFd::new(monitor.fd(), PollFlags::POLLIN),
                PollFd::new(self.stop.fd(), PollFlags::POLLIN),
            ];
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) | Err(Errno::EINTR) => {}
                Err(e) => return Err(anyhow::Error::from(e).context("waiting for uevents")),
            }
            if self.stop.is_triggered() {
                return Ok(());
            }
            while let Some(event) = monitor.read().context("reading uevents")? {
                match event {
                    MonitorEvent::Added(path) => self.plugged_in(&path),
                    MonitorEvent::Removed(path) => {
                        for c in &mut self.captures {
                            if c.path.as_ref() == Some(&path) {
                                c.path = None;
                            }
                        }
                    }
                    MonitorEvent::Overflow => {
                        warn!("missed some input device events; rescanning");
                        match discover() {
                            Ok(devices) => {
                                for dev in devices {
                                    if !self.is_captured(dev.path()) {
                                        self.add(dev);
                                    }
                                }
                            }
                            Err(e) => error!("{:#}", anyhow::Error::from(e)),
                        }
                    }
                }
            }
        }
    }

    fn plugged_in(&mut self, path: &Path) {
        // Already found by the startup scan (the monitor opens first).
        if self.is_captured(path) {
            return;
        }
        let dev = match InputDevice::open(path) {
            Ok(dev) => dev,
            Err(e) => {
                warn!(path = %path.display(), "can't open new input device: {e}");
                return;
            }
        };
        if dev.is_keyboard_or_mouse() {
            info!(path = %path.display(), name = dev.name(), "input device plugged in");
            let physical = dev.physical_device();
            self.add(dev);
            // Its media-key nodes may have been announced first.
            if let Some(physical) = physical {
                match discover_companions(&physical) {
                    Ok(companions) => {
                        for dev in companions {
                            if !self.is_captured(dev.path()) {
                                info!(path = %dev.path().display(), name = dev.name(), "input device plugged in");
                                self.add(dev);
                            }
                        }
                    }
                    Err(e) => error!("{:#}", anyhow::Error::from(e)),
                }
            }
        } else if self
            .live()
            .any(|c| c.physical.as_ref().is_some_and(|p| dev.is_companion_of(p)))
        {
            info!(path = %path.display(), name = dev.name(), "input device plugged in");
            self.add(dev);
        } else {
            debug!(path = %path.display(), name = dev.name(), "not a keyboard or mouse");
        }
    }

    /// The capture threads still running for a device that's plugged in.
    fn live(&self) -> impl Iterator<Item = &CaptureThread> {
        self.captures
            .iter()
            .filter(|c| c.path.is_some() && !c.thread.is_finished())
    }

    /// Whether a capture thread is still running for `path`.
    fn is_captured(&self, path: &Path) -> bool {
        self.live().any(|c| c.path.as_deref() == Some(path))
    }

    /// Makes sure clients can play what `dev` produces, then starts
    /// capturing it.
    fn add(&mut self, dev: InputDevice) {
        let Some(class) = State::add_capabilities(&self.state, &self.handle, &dev.capabilities())
        else {
            return;
        };
        let path = dev.path().to_owned();
        let physical = dev.physical_device();
        let name = format!(
            "capture {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        let (state, handle) = (Arc::clone(&self.state), self.handle.clone());
        let (stop, fatal) = (self.stop.clone(), self.fatal.clone());
        match thread::Builder::new()
            .name(name)
            .spawn(move || capture(dev, class, &state, &handle, &stop, &fatal))
        {
            Ok(thread) => {
                // Forget threads that have finished.
                self.captures.retain(|c| !c.thread.is_finished());
                self.captures.push(CaptureThread {
                    path: Some(path),
                    physical,
                    thread,
                });
            }
            Err(e) => error!(path = %path.display(), "spawning a capture thread: {e}"),
        }
    }
}

/// One device's capture thread: grab, then feed every frame (as `class`)
/// to the KM state until `stop` triggers or the device goes away.
fn capture(
    dev: InputDevice,
    class: DeviceClass,
    state: &Mutex<State>,
    handle: &Handle,
    stop: &Stop,
    fatal: &Stop,
) {
    let _fatal_on_panic = fatal.panic_guard();
    let path = dev.path().to_owned();
    let mut capture = match Capture::grab(dev, SETTLE, stop) {
        Ok(c) => c,
        Err(e) => {
            error!("{:#}", anyhow::Error::from(e));
            return;
        }
    };
    info!(path = %path.display(), name = capture.name(), %class, "grabbed");
    // Frames from it are relative to its current axis values (the kernel
    // drops ones that haven't changed), which nothing has seen yet.
    let axes = capture.absolute_state();
    if !axes.is_empty() {
        lock(state).km.set_absolute_state(class, &axes);
    }
    let end = capture.run(stop, |frame| {
        lock(state).step(handle, |km, out| {
            km.process_frame(class, frame, Instant::now(), out)
        });
    });
    match end {
        Ok(CaptureEnd::Stopped) => debug!(path = %path.display(), "released"),
        Ok(CaptureEnd::Gone) => warn!(path = %path.display(), "input device went away"),
        Err(e) => error!("{:#}", anyhow::Error::from(e)),
    }
}

/// Resends capabilities whose acknowledgment is overdue. Sleeps until
/// the next resend is due, or with none pending until a step schedules
/// one (see [`State::step`]), so an idle host never wakes.
fn timers(state: &Mutex<State>, handle: &Handle, stop: &Stop, fatal: &Stop) {
    let _fatal_on_panic = fatal.panic_guard();
    let wake = Arc::clone(&lock(state).timer.wake);
    loop {
        let timeout = {
            let mut s = lock(state);
            // Drained under the lock, so a step that moves the deadline
            // after this is seen by the poll below.
            let _ = wake.read();
            let due = s.km.next_deadline();
            s.timer.due = due;
            due.map_or(PollTimeout::NONE, |due| {
                // A millisecond over, since the timeout is truncated to
                // whole milliseconds and would wake just before the
                // deadline.
                let wait = due.saturating_duration_since(Instant::now()) + Duration::from_millis(1);
                PollTimeout::try_from(wait).unwrap_or(PollTimeout::MAX)
            })
        };
        let mut fds = [
            PollFd::new(stop.fd(), PollFlags::POLLIN),
            PollFd::new(wake.as_fd(), PollFlags::POLLIN),
        ];
        // An error (EINTR) just ends the sleep early.
        let _ = poll(&mut fds, timeout);
        if stop.is_triggered() {
            return;
        }
        lock(state).step(handle, |km, out| km.poll(Instant::now(), out));
    }
}
