//! The PipeWire side of niox audio: a thread of its own running a
//! PipeWire main loop in the user's session, with
//!
//! - **the niox sink**, while the [`Plan`] has hosts to send to: a
//!   stereo `Audio/Sink` node, made the default output, whose audio goes
//!   to each host. It's a stream of this process, so it exists exactly as
//!   long as the process does: if niox-session dies, the session manager
//!   moves everything playing into it back to a real output. Because apps
//!   play into it whether or not the machine has speakers, nothing depends
//!   on audio hardware. It reports the latency its audio picks up on
//!   the way to the hosts, so players delay their video to match (see
//!   [`Sink`]).
//! - **a player per client**, once that client's audio arrives: a
//!   playback stream into the default output, removed again once the
//!   client has been quiet for a few seconds. It tells the client how
//!   long its output path takes, which the client's sink adds to its
//!   latency (see [`Player::delay`]).
//!
//! The default output is set through the `default` metadata's
//! `default.configured.audio.sink`, the key `pactl set-default-sink` and
//! the desktop's sound settings write. When the sink goes away cleanly,
//! the previous choice is put back (unless the user picked another one in
//! the meantime). That choice outlives the connection: after a PipeWire
//! restart the session manager restores the key as the niox sink, and
//! what it replaced is still the one to put back. After a crash of
//! niox-session the key names a sink that no longer exists, so the
//! session manager falls back to the best real one, and picks the niox
//! sink again when niox-session comes back.
//!
//! If PipeWire isn't running, or goes away, the thread retries with
//! backoff; the plan is kept and applied once it's back.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::context::ContextRc;
use pw::core::CoreRc;
use pw::main_loop::{MainLoopRc, MainLoopWeak};
use pw::metadata::{Metadata, MetadataListener};
use pw::properties::properties;
use pw::registry::RegistryRc;
use pw::spa;
use pw::stream::{StreamListener, StreamRc, StreamState};
use pw::types::ObjectType;
use spa::utils::result::AsyncSeq;
use tracing::{debug, info, warn};

use crate::Receiver;
use crate::diag::{RateLimit, RtDiag, TimelineMonitor, frame_duration};
use crate::ring::{FRAME_BYTES, StereoRing};
use crate::streams::{CAPTURE_GAP, Delivery, FORMAT, Fader, Out, Plan, Streams};

/// The niox sink's node name, which the default-output setting refers to.
pub const SINK_NAME: &str = "niox_sink";

/// The metadata key holding the user's chosen default output.
const DEFAULT_SINK_KEY: &str = "default.configured.audio.sink";

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(10);

/// How long a clean shutdown waits for PipeWire to take the default
/// output back.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(1);

/// The PipeWire core's object id, for its errors.
const PW_ID_CORE: u32 = 0;

/// Linux's `EPIPE`: the core's error when PipeWire hangs up.
const EPIPE: i32 = 32;

/// Measured latencies the niox sink believes. Roc's measure assumes the
/// two machines' clocks agree; one outside this range is taken for
/// clocks that don't, and ignored.
const PLAUSIBLE_LATENCY: std::ops::RangeInclusive<Duration> =
    Duration::from_millis(1)..=Duration::from_secs(5);

/// Playback delays a host believes of its own players. PipeWire reports
/// nonsense now and then while a graph is being rearranged.
const PLAUSIBLE_DELAY: std::ops::RangeInclusive<Duration> = Duration::ZERO..=Duration::from_secs(2);

/// How far the measured latency has to move from the reported one before
/// the sink reports it again. Roc's measure wanders by a few
/// milliseconds; this keeps players from chasing it.
const LATENCY_STEP: Duration = Duration::from_millis(15);

/// Ringbuffer size in stereo frames (~341ms at 48 kHz; 128 KiB per stream).
/// Must be a power of two. Large enough to absorb power-saving PipeWire
/// quanta (up to 8192 frames) and worker scheduling delays under CPU load.
const RING_CAPACITY_FRAMES: usize = 16_384;

/// Minimum decoded cushion kept in a player's playback ringbuffer (30ms at
/// 48 kHz), absorbing CFS scheduling jitter under CPU load even at small
/// PipeWire quanta (128–512 frames).
const MIN_PLAY_BUFFER_FRAMES: usize = 1_440;

/// Maximum target fill for a player's playback ringbuffer (~256ms), leaving
/// headroom inside [`RING_CAPACITY_FRAMES`].
const MAX_PLAY_BUFFER_FRAMES: usize = 12_288;

/// Maximum frames decoded per Roc `pop_frame()` call on the worker thread so
/// one stream never monopolizes the worker while another needs service.
const WORKER_DECODE_CHUNK_FRAMES: usize = 2_048;

/// Polling period of the audio worker thread while at least one stream is
/// streaming. When no stream is streaming, the worker parks on a `Condvar`
/// with zero wakeups.
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Target decoded fill for a player's playback ringbuffer given PipeWire's
/// most recently requested quantum. Two quanta give at least one full
/// quantum of cushion after each RT `process()` pop.
fn play_target_frames(last_quantum: usize) -> usize {
    last_quantum
        .saturating_mul(2)
        .clamp(MIN_PLAY_BUFFER_FRAMES, MAX_PLAY_BUFFER_FRAMES)
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EngineError {
    #[error(transparent)]
    Audio(#[from] crate::Error),
    #[error("starting the PipeWire thread")]
    Thread(#[source] std::io::Error),
}

enum Command {
    Plan,
    /// A client's audio has arrived and it has no player yet.
    Want(String),
    Quit,
}

/// Runs the audio streams in the user's PipeWire. See the module docs.
///
/// Cheap to share: every method takes `&self` and may be called from any
/// thread. Dropping it shuts down cleanly ([`Engine::shutdown`]).
pub struct Engine {
    streams: Arc<Streams>,
    commands: Arc<Mutex<Option<pw::channel::Sender<Command>>>>,
    worker: Arc<WorkerState>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("streams", &self.streams)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Starts the PipeWire and audio worker threads with an empty plan.
    /// Bodies for the network go to `out`, which must never block.
    pub fn start(out: Out) -> Result<Self, EngineError> {
        static INIT: Once = Once::new();
        INIT.call_once(pw::init);

        let streams = Arc::new(Streams::new(out)?);
        let commands = Arc::new(Mutex::new(None));
        let worker = Arc::new(WorkerState::default());
        let stop = Arc::new(AtomicBool::new(false));
        let worker_thread = {
            let (streams, worker) = (Arc::clone(&streams), Arc::clone(&worker));
            thread::Builder::new()
                .name("audio-worker".into())
                .spawn(move || worker_loop(&streams, &worker))
                .map_err(EngineError::Thread)?
        };
        let thread = {
            let (streams, commands, pw_worker, stop) = (
                Arc::clone(&streams),
                Arc::clone(&commands),
                Arc::clone(&worker),
                Arc::clone(&stop),
            );
            match thread::Builder::new()
                .name("pipewire".into())
                .spawn(move || run(&streams, &commands, &pw_worker, &stop))
            {
                Ok(thread) => thread,
                Err(e) => {
                    worker.stop();
                    let _ = worker_thread.join();
                    return Err(EngineError::Thread(e));
                }
            }
        };
        Ok(Self {
            streams,
            commands,
            worker,
            stop,
            thread: Mutex::new(Some(thread)),
            worker_thread: Mutex::new(Some(worker_thread)),
        })
    }

    /// Switches to `plan`, keeping whatever streams it still wants.
    pub fn set_plan(&self, plan: Plan) {
        if self.streams.plan() != plan {
            self.streams.set_plan(plan);
            self.command(Command::Plan);
        }
    }

    /// Hands an audio body from `peer` to its stream. Never blocks.
    pub fn deliver(&self, peer: &str, body: &[u8]) {
        if self.streams.deliver(peer, body) == Delivery::Want {
            self.command(Command::Want(peer.to_owned()));
        }
    }

    /// Removes the niox sink (giving the default output back) and every
    /// player, and stops the PipeWire and worker threads. Waits up to about
    /// a second.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.command(Command::Quit);
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = thread {
            thread.thread().unpark();
            if thread.join().is_err() {
                warn!("the PipeWire thread panicked");
            }
        }
        self.worker.stop();
        let worker_thread = self
            .worker_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(worker_thread) = worker_thread
            && worker_thread.join().is_err()
        {
            warn!("the audio worker thread panicked");
        }
    }

    fn command(&self, command: Command) {
        if let Some(tx) = &*self.commands.lock().unwrap_or_else(PoisonError::into_inner) {
            // Fails only if the loop is gone, which is about to be noticed.
            let _ = tx.send(command);
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The thread: connects to PipeWire and runs the plan until told to stop,
/// reconnecting whenever the connection fails.
fn run(
    streams: &Arc<Streams>,
    commands: &Mutex<Option<pw::channel::Sender<Command>>>,
    worker: &Arc<WorkerState>,
    stop: &AtomicBool,
) {
    let mut retry = RETRY_MIN;
    let mut failing: Option<String> = None;
    // What the niox sink replaced as the default, kept across connections.
    let mut replaced = None;
    while !stop.load(Ordering::SeqCst) {
        match session(streams, commands, worker, stop, &mut replaced) {
            Ok(()) => {
                failing = None;
                retry = RETRY_MIN;
                if !stop.load(Ordering::SeqCst) {
                    info!("lost the connection to PipeWire; reconnecting");
                }
            }
            Err(e) => {
                let message = format!("connecting to PipeWire: {e}");
                if failing.as_deref() != Some(&message) {
                    warn!(
                        "{message}; retrying until it's available (niox-session needs PipeWire \
                         running as this user's sound server, with WirePlumber)"
                    );
                } else {
                    debug!("{message}");
                }
                failing = Some(message);
            }
        }
        *commands.lock().unwrap_or_else(PoisonError::into_inner) = None;
        if stop.load(Ordering::SeqCst) {
            break;
        }
        thread::park_timeout(retry);
        retry = (retry * 2).min(RETRY_MAX);
    }
}

/// Lock-free state shared between `niox_sink`'s RT `process()` callback, the
/// PipeWire main loop thread, and the audio worker thread.
struct SinkShared {
    ring: StereoRing,
    streaming: AtomicBool,
    timeline_reset: AtomicBool,
    /// Non-zero when the RT callback saw a pause longer than `CAPTURE_GAP`
    /// (milliseconds, clamped to >= 1).
    capture_gap_ms: AtomicU64,
    diag: RtDiag,
}

impl SinkShared {
    fn new() -> Self {
        Self {
            ring: StereoRing::new(RING_CAPACITY_FRAMES),
            streaming: AtomicBool::new(false),
            timeline_reset: AtomicBool::new(false),
            capture_gap_ms: AtomicU64::new(0),
            diag: RtDiag::default(),
        }
    }
}

/// Lock-free state shared between a player's RT `process()` callback, the
/// PipeWire main loop thread, and the audio worker thread.
struct PlayerShared {
    ring: StereoRing,
    streaming: AtomicBool,
    muted: AtomicBool,
    last_quantum: AtomicUsize,
    timeline_reset: AtomicBool,
    diag: RtDiag,
}

impl PlayerShared {
    fn new(muted: bool) -> Self {
        Self {
            ring: StereoRing::new(RING_CAPACITY_FRAMES),
            streaming: AtomicBool::new(false),
            muted: AtomicBool::new(muted),
            last_quantum: AtomicUsize::new(0),
            timeline_reset: AtomicBool::new(false),
            diag: RtDiag::default(),
        }
    }
}

struct ActivePlayer {
    receiver: Arc<Receiver>,
    shared: Arc<PlayerShared>,
}

#[derive(Default)]
struct WorkerStreams {
    sink: Option<Arc<SinkShared>>,
    players: HashMap<String, ActivePlayer>,
}

impl WorkerStreams {
    fn has_pending_work(&self) -> bool {
        if let Some(sink) = &self.sink
            && (sink.streaming.load(Ordering::Acquire) || sink.ring.len_frames() > 0)
        {
            return true;
        }
        self.players
            .values()
            .any(|p| p.shared.streaming.load(Ordering::Acquire))
    }
}

/// Coordinates the PipeWire main loop thread (which attaches and detaches
/// streams) with the audio worker thread (which drives Roc encode/decode and
/// IPC). Never touched by PipeWire's RT thread.
#[derive(Default)]
struct WorkerState {
    generation: AtomicU64,
    stop: AtomicBool,
    active: Mutex<WorkerStreams>,
    wake: Condvar,
}

impl WorkerState {
    fn set_sink(&self, sink: Arc<SinkShared>) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        active.sink = Some(sink);
        self.generation.fetch_add(1, Ordering::Release);
        self.wake.notify_one();
    }

    fn clear_sink(&self, sink: &Arc<SinkShared>) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if active.sink.as_ref().is_some_and(|s| Arc::ptr_eq(s, sink)) {
            active.sink = None;
            self.generation.fetch_add(1, Ordering::Release);
            self.wake.notify_one();
        }
    }

    fn insert_player(&self, peer: String, receiver: Arc<Receiver>, shared: Arc<PlayerShared>) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        active
            .players
            .insert(peer, ActivePlayer { receiver, shared });
        self.generation.fetch_add(1, Ordering::Release);
        self.wake.notify_one();
    }

    fn remove_player(&self, peer: &str, receiver: &Arc<Receiver>) {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if active
            .players
            .get(peer)
            .is_some_and(|p| Arc::ptr_eq(&p.receiver, receiver))
        {
            active.players.remove(peer);
            self.generation.fetch_add(1, Ordering::Release);
            self.wake.notify_one();
        }
    }

    fn notify(&self) {
        let _active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        self.wake.notify_one();
    }

    fn stop(&self) {
        let _active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        self.stop.store(true, Ordering::Release);
        self.wake.notify_all();
    }
}

/// Runs Roc encode/decode and IPC off PipeWire's RT thread, draining
/// `niox_sink`'s capture ringbuffer and keeping each streaming player's
/// playback ringbuffer topped up to its target fill.
fn worker_loop(streams: &Streams, worker: &WorkerState) {
    let mut capture_buf = vec![0.0f32; RING_CAPACITY_FRAMES * 2];
    let mut play_buf = vec![0.0f32; WORKER_DECODE_CHUNK_FRAMES * 2];
    let mut local_gen = u64::MAX;
    let mut local_sink: Option<Arc<SinkShared>> = None;
    let mut local_players: Vec<(String, Arc<Receiver>, Arc<PlayerShared>)> = Vec::new();

    loop {
        if worker.stop.load(Ordering::Acquire) {
            break;
        }
        let generation = worker.generation.load(Ordering::Acquire);
        if generation != local_gen {
            let active = worker.active.lock().unwrap_or_else(PoisonError::into_inner);
            local_sink = active.sink.clone();
            local_players.clear();
            local_players.extend(
                active.players.iter().map(|(peer, p)| {
                    (peer.clone(), Arc::clone(&p.receiver), Arc::clone(&p.shared))
                }),
            );
            local_gen = generation;
        }

        let mut any_streaming = false;

        if let Some(sink) = &local_sink {
            if sink.streaming.load(Ordering::Acquire) {
                any_streaming = true;
            }
            let frames = sink.ring.pop_f32(&mut capture_buf);
            if frames > 0 {
                let gap_ms = sink.capture_gap_ms.swap(0, Ordering::Acquire);
                let gap = (gap_ms > 0).then(|| Duration::from_millis(gap_ms));
                streams.capture_frames(&capture_buf[..frames * 2], gap);
            }
        }

        let has_paced = streams.flush_paced();

        for (peer, receiver, shared) in &local_players {
            if !shared.streaming.load(Ordering::Acquire) {
                continue;
            }
            any_streaming = true;
            let target = play_target_frames(shared.last_quantum.load(Ordering::Relaxed));
            loop {
                let avail = shared.ring.len_frames();
                if avail >= target {
                    break;
                }
                let need = (target - avail)
                    .min(shared.ring.free_frames())
                    .min(WORKER_DECODE_CHUNK_FRAMES);
                if need == 0 {
                    break;
                }
                let slice = &mut play_buf[..need * 2];
                streams.decode(peer, receiver, slice);
                if shared.ring.push_f32(slice) < need {
                    break;
                }
            }
        }

        if any_streaming || has_paced {
            thread::sleep(WORKER_POLL_INTERVAL);
        } else {
            let mut active = worker.active.lock().unwrap_or_else(PoisonError::into_inner);
            while !worker.stop.load(Ordering::Acquire)
                && worker.generation.load(Ordering::Acquire) == local_gen
                && !active.has_pending_work()
                && !streams.has_paced()
            {
                active = worker
                    .wake
                    .wait(active)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
}

/// Polls lock-free RT diagnostic counters on the main loop thread and emits
/// 5s rate-limited warnings.
#[derive(Default)]
struct RtDiagPoller {
    no_buffer: RateLimit,
    corrupted: RateLimit,
    xruns: RateLimit,
    slow_process: RateLimit,
    ring_xruns: RateLimit,
}

impl RtDiagPoller {
    fn poll_sink(&mut self, diag: &RtDiag) {
        let snap = diag.take();
        let now = Instant::now();
        if let Some(report) = self.no_buffer.record_many(snap.no_buffer, now) {
            if report.suppressed > 0 {
                warn!(
                    xruns = report.total,
                    suppressed = report.suppressed,
                    "PipeWire niox sink had no buffer available (xrun)"
                );
            } else {
                warn!(
                    xruns = report.total,
                    "PipeWire niox sink had no buffer available (xrun)"
                );
            }
        }
        if let Some(report) = self.corrupted.record_many(snap.corrupted, now) {
            if report.suppressed > 0 {
                warn!(
                    corrupted = report.total,
                    suppressed = report.suppressed,
                    "PipeWire niox sink received a corrupted audio chunk"
                );
            } else {
                warn!(
                    corrupted = report.total,
                    "PipeWire niox sink received a corrupted audio chunk"
                );
            }
        }
        if let Some(report) = self.xruns.record_many(snap.xruns, now) {
            let missed_ms = snap.last_missed_ms;
            if report.suppressed > 0 {
                warn!(
                    xruns = report.total,
                    suppressed = report.suppressed,
                    missed_ms,
                    "PipeWire niox sink xrun ({missed_ms}ms timeline gap, xruns={}, suppressed={})",
                    report.total,
                    report.suppressed,
                );
            } else {
                warn!(
                    xruns = report.total,
                    missed_ms,
                    "PipeWire niox sink xrun ({missed_ms}ms timeline gap, xruns={})",
                    report.total,
                );
            }
        }
        if let Some(report) = self.slow_process.record_many(snap.slow_process, now) {
            let elapsed_ms = snap.last_elapsed_ms;
            let budget_ms = snap.last_budget_ms;
            if report.suppressed > 0 {
                warn!(
                    count = report.total,
                    suppressed = report.suppressed,
                    elapsed_ms,
                    budget_ms,
                    "PipeWire niox sink process callback overran its quantum ({elapsed_ms}ms > {budget_ms}ms, count={}, suppressed={})",
                    report.total,
                    report.suppressed,
                );
            } else {
                warn!(
                    count = report.total,
                    elapsed_ms,
                    budget_ms,
                    "PipeWire niox sink process callback overran its quantum ({elapsed_ms}ms > {budget_ms}ms, count={})",
                    report.total,
                );
            }
        }
        if let Some(report) = self.ring_xruns.record_many(snap.ring_xruns, now) {
            if report.suppressed > 0 {
                warn!(
                    overruns = report.total,
                    suppressed = report.suppressed,
                    "PipeWire niox sink capture ringbuffer overran (audio worker behind, overruns={}, suppressed={})",
                    report.total,
                    report.suppressed,
                );
            } else {
                warn!(
                    overruns = report.total,
                    "PipeWire niox sink capture ringbuffer overran (audio worker behind, overruns={})",
                    report.total,
                );
            }
        }
    }

    fn poll_player(&mut self, peer: &str, diag: &RtDiag) {
        let snap = diag.take();
        let now = Instant::now();
        if let Some(report) = self.no_buffer.record_many(snap.no_buffer, now) {
            if report.suppressed > 0 {
                warn!(
                    peer,
                    xruns = report.total,
                    suppressed = report.suppressed,
                    "PipeWire player had no buffer available (xrun)"
                );
            } else {
                warn!(
                    peer,
                    xruns = report.total,
                    "PipeWire player had no buffer available (xrun)"
                );
            }
        }
        if let Some(report) = self.xruns.record_many(snap.xruns, now) {
            let missed_ms = snap.last_missed_ms;
            if report.suppressed > 0 {
                warn!(
                    peer,
                    xruns = report.total,
                    suppressed = report.suppressed,
                    missed_ms,
                    "PipeWire player xrun for {peer} ({missed_ms}ms timeline gap, xruns={}, suppressed={})",
                    report.total,
                    report.suppressed,
                );
            } else {
                warn!(
                    peer,
                    xruns = report.total,
                    missed_ms,
                    "PipeWire player xrun for {peer} ({missed_ms}ms timeline gap, xruns={})",
                    report.total,
                );
            }
        }
        if let Some(report) = self.slow_process.record_many(snap.slow_process, now) {
            let elapsed_ms = snap.last_elapsed_ms;
            let budget_ms = snap.last_budget_ms;
            if report.suppressed > 0 {
                warn!(
                    peer,
                    count = report.total,
                    suppressed = report.suppressed,
                    elapsed_ms,
                    budget_ms,
                    "PipeWire player process callback for {peer} overran its quantum ({elapsed_ms}ms > {budget_ms}ms, count={}, suppressed={})",
                    report.total,
                    report.suppressed,
                );
            } else {
                warn!(
                    peer,
                    count = report.total,
                    elapsed_ms,
                    budget_ms,
                    "PipeWire player process callback for {peer} overran its quantum ({elapsed_ms}ms > {budget_ms}ms, count={})",
                    report.total,
                );
            }
        }
        if let Some(report) = self.ring_xruns.record_many(snap.ring_xruns, now) {
            if report.suppressed > 0 {
                warn!(
                    peer,
                    underruns = report.total,
                    suppressed = report.suppressed,
                    "PipeWire player playback ringbuffer underran for {peer} (audio worker behind, underruns={}, suppressed={})",
                    report.total,
                    report.suppressed,
                );
            } else {
                warn!(
                    peer,
                    underruns = report.total,
                    "PipeWire player playback ringbuffer underran for {peer} (audio worker behind, underruns={})",
                    report.total,
                );
            }
        }
    }
}

/// What the loop has made, on the PipeWire thread.
struct State {
    core: CoreRc,
    streams: Arc<Streams>,
    worker: Arc<WorkerState>,
    sink: Option<Sink>,
    players: HashMap<String, Player>,
    default: DefaultSink,
    /// The sync that tells the metadata's first values are in.
    metadata_sync: Option<AsyncSeq>,
    /// Shutting down: the sync that says PipeWire has seen everything, and
    /// when to give up waiting for it.
    quitting: Option<(Option<AsyncSeq>, Instant)>,
}

/// The niox sink.
///
/// [`Drop`] disconnects `stream` first so PipeWire stops and synchronizes
/// with its RT data thread before `_process_listener` is unregistered and
/// freed; fields then drop in declaration order (listeners before `stream`).
///
/// Its input port carries a `Latency` param, the extra time its audio
/// takes to be heard: PipeWire adds it to the delay every stream playing
/// into the sink is told about, which is what players (through
/// pipewire-pulse, PulseAudio's `pa_stream_get_latency`) hold video back
/// by. It starts at the plan's latency target, which is the host's too
/// unless the two are configured differently, and follows Roc's measured
/// end-to-end latency once the hosts' feedback reports it.
struct Sink {
    _process_listener: StreamListener<SinkRt>,
    _state_listener: StreamListener<()>,
    stream: StreamRc,
    shared: Arc<SinkShared>,
    worker: Arc<WorkerState>,
    diag: RtDiagPoller,
    /// The latency the port reports, and whether it was measured.
    reported: (Duration, bool),
}

impl Drop for Sink {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
        self.worker.clear_sink(&self.shared);
        self.poll_diag();
    }
}

impl Sink {
    /// Reports the hosts' measured latency, if it's in and has moved far
    /// enough from what's reported.
    fn follow_latency(&mut self, streams: &Streams) {
        let Some(measured) = streams
            .send_latency()
            .filter(|l| PLAUSIBLE_LATENCY.contains(l))
        else {
            return;
        };
        let (reported, was_measured) = self.reported;
        if was_measured && measured.abs_diff(reported) < LATENCY_STEP {
            return;
        }
        if self.report(measured, true) {
            let latency_ms = measured.as_millis();
            if was_measured {
                debug!(latency_ms, "niox sink latency changed");
            } else {
                info!(latency_ms, "niox sink reports its measured latency");
            }
        }
    }

    /// Follows a new latency target, until a measured latency is in.
    fn follow_target(&mut self, target: Duration) {
        let (reported, measured) = self.reported;
        if !measured && reported != target {
            self.report(target, false);
        }
    }

    /// Sets the port's `Latency` param. Whether it worked.
    fn report(&mut self, latency: Duration, measured: bool) -> bool {
        let param = latency_param(latency);
        let Some(pod) = spa::pod::Pod::from_bytes(&param) else {
            return false;
        };
        if let Err(e) = self.stream.update_params(&mut [pod]) {
            warn!("updating the niox sink's latency: {e}");
            return false;
        }
        self.reported = (latency, measured);
        true
    }

    fn poll_diag(&mut self) {
        self.diag.poll_sink(&self.shared.diag);
    }
}

/// A host player for one client.
///
/// [`Drop`] disconnects `stream` first so PipeWire stops and synchronizes
/// with its RT data thread before `_process_listener` is unregistered and
/// freed; fields then drop in declaration order (listeners before `stream`).
struct Player {
    _process_listener: StreamListener<PlayerRt>,
    _state_listener: StreamListener<()>,
    stream: StreamRc,
    peer: String,
    receiver: Arc<Receiver>,
    shared: Arc<PlayerShared>,
    worker: Arc<WorkerState>,
    diag: RtDiagPoller,
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
        self.worker.remove_player(&self.peer, &self.receiver);
        self.poll_diag();
    }
}

impl Player {
    /// How long decoded audio takes from this player to be heard: the
    /// graph's delay to the output device (its quantum, any filters, and
    /// the device's own latency, a Bluetooth output's included), the frames
    /// waiting in the stream's resampler, and the decoded frames queued in
    /// the playback ringbuffer. Roc's end-to-end latency stops where the
    /// worker reads the decoder, so this is the rest of the way. `None`
    /// while the stream isn't running.
    fn delay(&self) -> Option<Duration> {
        let time = self.stream.time().ok()?;
        let rate = time.rate();
        if rate.num == 0 || rate.denom == 0 {
            return None;
        }
        // `delay` is in ticks of `rate` (seconds per tick), `buffered` and
        // `ring` in the stream's own frames.
        let ticks = u64::try_from(time.delay()).ok()?;
        let graph = ticks
            .saturating_mul(1_000_000_000)
            .saturating_mul(u64::from(rate.num))
            / u64::from(rate.denom);
        let buffered = time.buffered().saturating_mul(1_000_000_000) / u64::from(FORMAT.rate);
        let ring = (self.shared.ring.len_frames() as u64).saturating_mul(1_000_000_000)
            / u64::from(FORMAT.rate);
        Some(Duration::from_nanos(
            graph.saturating_add(buffered).saturating_add(ring),
        ))
    }

    fn poll_diag(&mut self) {
        self.diag.poll_player(&self.peer, &self.shared.diag);
    }
}

/// A metadata value and its type.
type Value = (Option<String>, String);

/// Making the niox sink the default output, and giving it back.
#[derive(Default)]
struct DefaultSink {
    metadata: Option<(Metadata, MetadataListener)>,
    /// The `default` metadata has reported its current values.
    synced: bool,
    /// The current value of [`DEFAULT_SINK_KEY`] (type, value).
    configured: Rc<RefCell<Option<Value>>>,
    /// While the niox sink is the default: what it replaced.
    replaced: Option<Option<Value>>,
    /// What it replaced when an earlier connection to PipeWire ended,
    /// until it's claimed again.
    carried: Option<Option<Value>>,
}

impl DefaultSink {
    fn ours() -> String {
        format!("{{\"name\":\"{SINK_NAME}\"}}")
    }

    fn is_ours(value: Option<&Value>) -> bool {
        value.is_some_and(|(_, v)| json_name(v).as_deref() == Some(SINK_NAME))
    }

    /// Makes the niox sink the default, once the metadata is known.
    fn claim(&mut self) {
        let Some((metadata, _)) = &self.metadata else {
            return;
        };
        if !self.synced || self.replaced.is_some() {
            return;
        }
        let current = self.configured.borrow().clone();
        self.replaced = Some(Self::to_put_back(current, self.carried.take()));
        let ours = (Some("Spa:String:JSON".to_owned()), Self::ours());
        metadata.set_property(0, DEFAULT_SINK_KEY, ours.0.as_deref(), Some(&ours.1));
        // As PipeWire will echo it, so a release that comes first still
        // sees it as ours.
        *self.configured.borrow_mut() = Some(ours);
        info!("niox sink is the default output");
    }

    /// What to put back when the niox sink goes, given the key's value as
    /// it's claimed and what an earlier connection carried. A key naming
    /// the niox sink was restored by the session manager: after a
    /// PipeWire restart, the carried value is the one to put back; after a
    /// crash of niox-session it's lost, and there's nothing better than
    /// nothing, which lets the session manager choose. Anything else is
    /// the user's choice, newer than what's carried.
    fn to_put_back(current: Option<Value>, carried: Option<Option<Value>>) -> Option<Value> {
        if Self::is_ours(current.as_ref()) {
            carried.flatten()
        } else {
            current
        }
    }

    /// What to carry into the next connection: what the niox sink
    /// replaced, if it was the default when this one ended, or what this
    /// one was handed and never claimed.
    fn carry(&mut self) -> Option<Option<Value>> {
        self.replaced.take().or_else(|| self.carried.take())
    }

    /// Puts back what the niox sink replaced, unless the user has chosen
    /// something else since.
    fn release(&mut self) {
        let Some(replaced) = self.replaced.take() else {
            return;
        };
        let Some((metadata, _)) = &self.metadata else {
            return;
        };
        if !Self::is_ours(self.configured.borrow().as_ref()) {
            return;
        }
        match &replaced {
            Some((type_, value)) => {
                metadata.set_property(0, DEFAULT_SINK_KEY, type_.as_deref(), Some(value));
            }
            None => metadata.set_property(0, DEFAULT_SINK_KEY, None, None),
        }
        info!("gave the default output back");
    }
}

/// The `name` in a `{"name": "..."}` metadata value.
fn json_name(value: &str) -> Option<String> {
    let rest = value.split_once("\"name\"")?.1;
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    Some(rest.split_once('"')?.0.to_owned())
}

/// One connection to PipeWire, until it fails or the engine stops.
/// `replaced` is what the niox sink replaced as the default, carried in
/// from the last connection and out to the next.
fn session(
    streams: &Arc<Streams>,
    commands: &Mutex<Option<pw::channel::Sender<Command>>>,
    worker: &Arc<WorkerState>,
    stop: &AtomicBool,
    replaced: &mut Option<Option<Value>>,
) -> Result<(), pw::Error> {
    let mainloop = MainLoopRc::new(None)?;
    let context = ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(Some(properties! {
        *pw::keys::APP_NAME => "niox",
    }))?;
    info!("connected to PipeWire");

    let state = Rc::new(RefCell::new(State {
        core: core.clone(),
        streams: Arc::clone(streams),
        worker: Arc::clone(worker),
        sink: None,
        players: HashMap::new(),
        default: DefaultSink {
            carried: replaced.clone(),
            ..DefaultSink::default()
        },
        metadata_sync: None,
        quitting: None,
    }));

    // PipeWire going away ends the session.
    let _core_listener = core
        .add_listener_local()
        .error({
            let mainloop = mainloop.downgrade();
            move |id, _seq, res, message| {
                if id == PW_ID_CORE && res == -EPIPE {
                    quit(&mainloop);
                } else {
                    warn!(id, res, "PipeWire: {message}");
                }
            }
        })
        .done({
            let (state, mainloop) = (Rc::downgrade(&state), mainloop.downgrade());
            move |id, seq| {
                let Some(state) = state.upgrade() else {
                    return;
                };
                if id != PW_ID_CORE {
                    return;
                }
                let mut state = state.borrow_mut();
                if state.quitting.is_some_and(|(q, _)| q == Some(seq)) {
                    quit(&mainloop);
                } else if state.metadata_sync == Some(seq) {
                    state.default.synced = true;
                    if state.sink.is_some() {
                        state.default.claim();
                    }
                }
            }
        })
        .register();

    let registry = core.get_registry_rc()?;
    let _registry_listener = registry
        .add_listener_local()
        .global({
            let (state, registry) = (Rc::downgrade(&state), registry.downgrade());
            move |global| {
                let is_default = global.type_ == ObjectType::Metadata
                    && global
                        .props
                        .is_some_and(|p| p.get("metadata.name") == Some("default"));
                if let (true, Some(state), Some(registry)) =
                    (is_default, state.upgrade(), registry.upgrade())
                {
                    bind_default(&state, &registry, global);
                }
            }
        })
        .register();

    let (tx, rx) = pw::channel::channel();
    *commands.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
    let _commands = rx.attach(mainloop.loop_(), {
        let (state, mainloop) = (Rc::downgrade(&state), mainloop.downgrade());
        move |command| {
            let Some(state) = state.upgrade() else {
                return;
            };
            match command {
                Command::Plan => apply_plan(&state),
                Command::Want(peer) => add_player(&state, &peer),
                Command::Quit => shut_down(&state, &mainloop),
            }
        }
    });

    // Once a second: remove quiet clients' players, tell the others'
    // clients their playback delay, bring the sink's latency up to date,
    // and give up on a shutdown PipeWire never confirmed.
    let tick = Duration::from_secs(1);
    let timer = mainloop.loop_().add_timer({
        let (state, mainloop) = (Rc::downgrade(&state), mainloop.downgrade());
        move |_| {
            let Some(state) = state.upgrade() else {
                return;
            };
            if state
                .borrow()
                .quitting
                .is_some_and(|(_, deadline)| Instant::now() >= deadline)
            {
                quit(&mainloop);
                return;
            }
            let gone = state.borrow().streams.idle_check();
            let mut state = state.borrow_mut();
            for peer in gone {
                if state.players.remove(&peer).is_some() {
                    info!(peer, "stopped playing a quiet client's audio");
                }
            }
            let State {
                sink,
                streams,
                players,
                ..
            } = &mut *state;
            for (peer, player) in players.iter_mut() {
                player.poll_diag();
                // Sent every time: it's tiny, and a datagram can be lost.
                if let Some(delay) = player.delay().filter(|d| PLAUSIBLE_DELAY.contains(d)) {
                    streams.report_delay(peer, delay);
                }
            }
            if let Some(sink) = sink {
                sink.poll_diag();
                sink.follow_latency(streams);
            }
        }
    });
    let _ = timer.update_timer(Some(tick), Some(tick));

    // A stop that came before the channel was in place.
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    // Receivers left from a previous connection have no players.
    streams.clear_receivers();
    apply_plan(&state);
    mainloop.run();

    let mut state = state.borrow_mut();
    *replaced = state.default.carry();
    state.players.clear();
    state.sink = None;
    streams.clear_receivers();
    Ok(())
}

fn quit(mainloop: &MainLoopWeak) {
    if let Some(mainloop) = mainloop.upgrade() {
        mainloop.quit();
    }
}

/// Binds the `default` metadata, tracks the configured default output,
/// and syncs so the first values are in before the sink claims it.
fn bind_default(
    state: &Rc<RefCell<State>>,
    registry: &RegistryRc,
    global: &pw::registry::GlobalObject<&spa::utils::dict::DictRef>,
) {
    let metadata: Metadata = match registry.bind(global) {
        Ok(m) => m,
        Err(e) => {
            warn!("binding PipeWire's default metadata: {e}");
            return;
        }
    };
    let configured = Rc::clone(&state.borrow().default.configured);
    let listener = metadata
        .add_listener_local()
        .property(move |subject, key, type_, value| {
            if subject == 0 && (key == Some(DEFAULT_SINK_KEY) || key.is_none()) {
                *configured.borrow_mut() = value.map(|v| (type_.map(str::to_owned), v.to_owned()));
            }
            0
        })
        .register();
    let mut state = state.borrow_mut();
    state.default.metadata = Some((metadata, listener));
    state.default.synced = false;
    match state.core.sync(0) {
        Ok(seq) => state.metadata_sync = Some(seq),
        Err(e) => warn!("syncing with PipeWire: {e}"),
    }
}

/// Brings the sink and players in line with the plan.
fn apply_plan(state: &Rc<RefCell<State>>) {
    let plan = state.borrow().streams.plan();
    // `Streams` has already dropped the receivers the plan no longer
    // wants (or wants at another latency); their players go too.
    {
        let mut s = state.borrow_mut();
        let streams = Arc::clone(&s.streams);
        s.players
            .retain(|peer, player| streams.is_current(peer, &player.receiver));
        for (peer, player) in &s.players {
            let muted = plan.muted.iter().any(|p| p == peer);
            player.shared.muted.store(muted, Ordering::Relaxed);
        }
    }
    let want_sink = !plan.send_to.is_empty();
    if let Some(sink) = &mut state.borrow_mut().sink {
        sink.follow_target(plan.latency);
    }
    let have_sink = state.borrow().sink.is_some();
    if want_sink && !have_sink {
        match make_sink(state, &plan) {
            Ok(sink) => {
                let mut s = state.borrow_mut();
                s.sink = Some(sink);
                s.default.claim();
            }
            Err(e) => warn!("making the niox sink: {e}"),
        }
    } else if !want_sink && have_sink {
        let mut s = state.borrow_mut();
        s.default.release();
        s.sink = None;
        info!("removed the niox sink");
    }
}

fn sink_description(plan: &Plan) -> String {
    match plan.send_to.as_slice() {
        [host] => format!("niox → {host}"),
        _ => "niox".into(),
    }
}

/// The stream format both kinds of stream take.
fn format_param() -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(FORMAT.rate);
    info.set_channels(2);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    serialize(spa::pod::Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Format,
        id: spa::sys::SPA_PARAM_EnumFormat,
        properties: info.into(),
    })
}

/// The niox sink's `Latency` param: audio played into it is heard
/// `latency` later than PipeWire's graph alone would say. It describes
/// the input port's downstream side, as a sink's latency does.
fn latency_param(latency: Duration) -> Vec<u8> {
    use spa::pod::{Property, Value};
    let ns = i64::try_from(latency.as_nanos()).unwrap_or(i64::MAX);
    serialize(spa::pod::Object {
        type_: spa::sys::SPA_TYPE_OBJECT_ParamLatency,
        id: spa::sys::SPA_PARAM_Latency,
        properties: vec![
            Property::new(
                spa::sys::SPA_PARAM_LATENCY_direction,
                Value::Id(spa::utils::Id(spa::sys::SPA_DIRECTION_INPUT)),
            ),
            Property::new(spa::sys::SPA_PARAM_LATENCY_minQuantum, Value::Float(0.0)),
            Property::new(spa::sys::SPA_PARAM_LATENCY_maxQuantum, Value::Float(0.0)),
            Property::new(spa::sys::SPA_PARAM_LATENCY_minRate, Value::Int(0)),
            Property::new(spa::sys::SPA_PARAM_LATENCY_maxRate, Value::Int(0)),
            Property::new(spa::sys::SPA_PARAM_LATENCY_minNs, Value::Long(ns)),
            Property::new(spa::sys::SPA_PARAM_LATENCY_maxNs, Value::Long(ns)),
        ],
    })
}

fn serialize(object: spa::pod::Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .unwrap_or_default()
}

/// Floor for slow-callback warnings, so tiny quanta don't warn on minor jitter.
const MIN_PROCESS_BUDGET: Duration = Duration::from_millis(2);

/// The niox sink's state owned exclusively by PipeWire's RT data thread.
struct SinkRt {
    shared: Arc<SinkShared>,
    timeline: TimelineMonitor,
    last_capture: Option<(Instant, Duration)>,
}

/// A player's state owned exclusively by PipeWire's RT data thread.
struct PlayerRt {
    shared: Arc<PlayerShared>,
    fader: Fader,
    timeline: TimelineMonitor,
    /// True once the worker has primed the playback ringbuffer with at least
    /// one full quantum, so startup silence isn't flagged as an underrun.
    primed: bool,
}

fn make_sink(state: &Rc<RefCell<State>>, plan: &Plan) -> Result<Sink, pw::Error> {
    let (core, worker) = {
        let s = state.borrow();
        (s.core.clone(), Arc::clone(&s.worker))
    };
    let stream = StreamRc::new(
        core,
        SINK_NAME,
        properties! {
            *pw::keys::MEDIA_CLASS => "Audio/Sink",
            *pw::keys::NODE_NAME => SINK_NAME,
            *pw::keys::NODE_DESCRIPTION => sink_description(plan),
            *pw::keys::MEDIA_ICON_NAME => "network-wired",
        },
    )?;
    let shared = Arc::new(SinkShared::new());
    let state_listener = stream
        .add_local_listener::<()>()
        .state_changed({
            let (shared, worker) = (Arc::clone(&shared), Arc::clone(&worker));
            move |_, _, old, new| {
                let streaming = matches!(new, StreamState::Streaming);
                if !streaming {
                    shared.timeline_reset.store(true, Ordering::Release);
                }
                shared.streaming.store(streaming, Ordering::Release);
                if streaming {
                    worker.notify();
                }
                if let StreamState::Error(e) = &new {
                    warn!("niox sink: {e}");
                } else {
                    debug!(?old, ?new, "niox sink");
                }
            }
        })
        .register()?;
    let rt = SinkRt {
        shared: Arc::clone(&shared),
        timeline: TimelineMonitor::default(),
        last_capture: None,
    };
    let process_listener = stream
        .add_local_listener_with_user_data(rt)
        .process(|stream, rt| {
            let started = Instant::now();
            if rt.shared.timeline_reset.swap(false, Ordering::Acquire) {
                rt.timeline.reset();
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                rt.shared.diag.record_no_buffer();
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let chunk = data.chunk();
            if chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED) {
                rt.shared.diag.record_corrupted();
            }
            let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
            let Some(bytes) = data.data() else {
                return;
            };
            let Some(bytes) = bytes.get(offset..offset + size) else {
                return;
            };
            let frames = bytes.len() / FRAME_BYTES;
            let bytes = &bytes[..frames * FRAME_BYTES];
            if frames > 0 {
                if let Ok(time) = stream.time()
                    && let Some(missed) = rt.timeline.check(
                        time.ticks(),
                        time.rate().num,
                        time.rate().denom,
                        frames,
                        Some(CAPTURE_GAP),
                    )
                {
                    rt.shared.diag.record_xrun(missed);
                }
                let length = frame_duration(frames);
                if let Some((last, prev_len)) = rt.last_capture.replace((started, length)) {
                    let elapsed = started.saturating_duration_since(last);
                    if elapsed > prev_len + CAPTURE_GAP {
                        let gap_ms = u64::try_from(elapsed.saturating_sub(prev_len).as_millis())
                            .unwrap_or(u64::MAX)
                            .max(1);
                        rt.shared.capture_gap_ms.store(gap_ms, Ordering::Release);
                    }
                }
                if rt.shared.ring.push_le_bytes(bytes) < frames {
                    rt.shared.diag.record_ring_xrun();
                }
            }
            drop(buffer);
            let elapsed = started.elapsed();
            let budget = frame_duration(frames);
            if frames > 0 && elapsed > budget.max(MIN_PROCESS_BUDGET) {
                rt.shared.diag.record_slow_process(elapsed, budget);
            }
        })
        .register()?;
    let format = format_param();
    let latency = latency_param(plan.latency);
    let mut params = [
        spa::pod::Pod::from_bytes(&format).ok_or(pw::Error::CreationFailed)?,
        spa::pod::Pod::from_bytes(&latency).ok_or(pw::Error::CreationFailed)?,
    ];
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;
    worker.set_sink(Arc::clone(&shared));
    info!(
        hosts = ?plan.send_to,
        latency_ms = plan.latency.as_millis(),
        "made the niox sink"
    );
    Ok(Sink {
        _process_listener: process_listener,
        _state_listener: state_listener,
        stream,
        shared,
        worker,
        diag: RtDiagPoller::default(),
        reported: (plan.latency, false),
    })
}

fn add_player(state: &Rc<RefCell<State>>, peer: &str) {
    let streams = Arc::clone(&state.borrow().streams);
    // A player whose receiver `Streams` has already dropped (a plan change
    // whose `Command::Plan` is still queued behind this ask) goes now.
    // Returning instead would leave the ask unanswered, and `Streams`
    // never asks twice, so the client would stay silent.
    let mut s = state.borrow_mut();
    if let Some(player) = s.players.get(peer) {
        if streams.is_current(peer, &player.receiver) {
            return;
        }
        s.players.remove(peer);
    }
    drop(s);
    let receiver = match streams.add_receiver(peer) {
        Ok(Some(receiver)) => receiver,
        Ok(None) => return,
        Err(e) => {
            warn!(peer, "can't play this client's audio: {e}");
            return;
        }
    };
    match make_player(state, peer, receiver) {
        Ok(player) => {
            info!(peer, "a client's audio arrived; playing it");
            state.borrow_mut().players.insert(peer.to_owned(), player);
        }
        Err(e) => warn!(peer, "making a player for this client: {e}"),
    }
}

fn make_player(
    state: &Rc<RefCell<State>>,
    peer: &str,
    receiver: Arc<Receiver>,
) -> Result<Player, pw::Error> {
    let (core, streams, worker) = {
        let s = state.borrow();
        (
            s.core.clone(),
            Arc::clone(&s.streams),
            Arc::clone(&s.worker),
        )
    };
    let stream = StreamRc::new(
        core,
        &format!("niox: {peer}"),
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::MEDIA_NAME => peer,
            *pw::keys::NODE_NAME => format!("niox_from_{peer}"),
            *pw::keys::NODE_DESCRIPTION => format!("niox: {peer}"),
            *pw::keys::APP_NAME => "niox",
            // With no output to link to, WirePlumber leaves the stream
            // waiting for one instead of failing it.
            "node.linger" => "true",
        },
    )?;
    let initial_gain = streams.gain(peer);
    let shared = Arc::new(PlayerShared::new(initial_gain == 0.0));
    let peer_owned = peer.to_owned();
    let state_listener = stream
        .add_local_listener::<()>()
        .state_changed({
            let (peer, streams, receiver, shared, worker) = (
                peer_owned.clone(),
                Arc::clone(&streams),
                Arc::clone(&receiver),
                Arc::clone(&shared),
                Arc::clone(&worker),
            );
            move |_, _, old, new| {
                let streaming = matches!(new, StreamState::Streaming);
                if !streaming {
                    shared.timeline_reset.store(true, Ordering::Release);
                }
                shared.streaming.store(streaming, Ordering::Release);
                streams.set_output(&peer, &receiver, streaming);
                if streaming {
                    worker.notify();
                }
                if let StreamState::Error(e) = &new {
                    warn!(peer, "player: {e}");
                } else {
                    debug!(peer, ?old, ?new, "player");
                }
            }
        })
        .register()?;
    let rt = PlayerRt {
        shared: Arc::clone(&shared),
        // Starts where the plan has it: a muted client starts silent.
        fader: Fader::new(initial_gain),
        timeline: TimelineMonitor::default(),
        primed: false,
    };
    let process_listener = stream
        .add_local_listener_with_user_data(rt)
        .process(|stream, rt| {
            let started = Instant::now();
            if rt.shared.timeline_reset.swap(false, Ordering::Acquire) {
                rt.timeline.reset();
                rt.primed = false;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                rt.shared.diag.record_no_buffer();
                return;
            };
            let requested = usize::try_from(buffer.requested()).unwrap_or(usize::MAX);
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let Some(bytes) = data.data() else {
                return;
            };
            let mut frames = bytes.len() / FRAME_BYTES;
            if requested > 0 {
                frames = frames.min(requested);
            }
            if frames > 0 {
                rt.shared.last_quantum.store(frames, Ordering::Relaxed);
                if let Ok(time) = stream.time()
                    && let Some(missed) = rt.timeline.check(
                        time.ticks(),
                        time.rate().num,
                        time.rate().denom,
                        frames,
                        None,
                    )
                {
                    rt.shared.diag.record_xrun(missed);
                }
                let target_gain = if rt.shared.muted.load(Ordering::Relaxed) {
                    0.0
                } else {
                    1.0
                };
                let popped = rt.shared.ring.pop_to_le_bytes_with_fader(
                    bytes,
                    frames,
                    &mut rt.fader,
                    target_gain,
                );
                if popped == frames {
                    rt.primed = true;
                } else if rt.primed {
                    rt.shared.diag.record_ring_xrun();
                }
            }
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = FRAME_BYTES as i32;
            *chunk.size_mut() = (frames * FRAME_BYTES) as u32;
            drop(buffer);
            let elapsed = started.elapsed();
            let budget = frame_duration(frames);
            if frames > 0 && elapsed > budget.max(MIN_PROCESS_BUDGET) {
                rt.shared.diag.record_slow_process(elapsed, budget);
            }
        })
        .register()?;
    let format = format_param();
    let mut params = [spa::pod::Pod::from_bytes(&format).ok_or(pw::Error::CreationFailed)?];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;
    worker.insert_player(
        peer_owned.clone(),
        Arc::clone(&receiver),
        Arc::clone(&shared),
    );
    Ok(Player {
        _process_listener: process_listener,
        _state_listener: state_listener,
        stream,
        peer: peer_owned,
        receiver,
        shared,
        worker,
        diag: RtDiagPoller::default(),
    })
}

/// A clean stop: give the default output back, remove everything, and
/// quit once PipeWire has seen it (a round trip), or after
/// [`SHUTDOWN_WAIT`].
fn shut_down(state: &Rc<RefCell<State>>, mainloop: &MainLoopWeak) {
    let mut s = state.borrow_mut();
    s.players.clear();
    s.default.release();
    s.sink = None;
    match s.core.sync(1) {
        Ok(seq) => s.quitting = Some((Some(seq), Instant::now() + SHUTDOWN_WAIT)),
        Err(_) => {
            drop(s);
            quit(mainloop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_names() {
        assert_eq!(
            json_name(r#"{ "name": "alsa_output.pci" }"#).as_deref(),
            Some("alsa_output.pci")
        );
        assert_eq!(json_name(&DefaultSink::ours()).as_deref(), Some(SINK_NAME));
        assert_eq!(json_name("{}"), None);
        assert!(DefaultSink::is_ours(Some(&(None, DefaultSink::ours()))));
        assert!(!DefaultSink::is_ours(Some(&(
            None,
            r#"{"name":"alsa_output.pci"}"#.into()
        ))));
        assert!(!DefaultSink::is_ours(None));
    }

    /// A key restored as the niox sink puts back what was carried (or
    /// nothing, with nothing carried); any other value is the user's
    /// newer choice.
    #[test]
    fn put_back_after_reconnect() {
        let ours = Some((None, DefaultSink::ours()));
        let speakers = Some((None, r#"{"name":"speakers"}"#.to_owned()));
        let headset = Some((None, r#"{"name":"headset"}"#.to_owned()));
        let put_back = DefaultSink::to_put_back;
        assert_eq!(put_back(ours.clone(), Some(speakers.clone())), speakers);
        assert_eq!(put_back(ours.clone(), Some(None)), None);
        assert_eq!(put_back(ours, None), None);
        assert_eq!(put_back(headset.clone(), Some(speakers.clone())), headset);
        assert_eq!(put_back(None, Some(speakers)), None);
        assert_eq!(put_back(headset.clone(), None), headset);
    }

    /// A connection that ends with the niox sink as the default carries
    /// what it replaced; one that never claimed passes on what it got.
    #[test]
    fn carry_across_connections() {
        let speakers = Some((None, r#"{"name":"speakers"}"#.to_owned()));
        let mut default = DefaultSink {
            replaced: Some(speakers.clone()),
            ..DefaultSink::default()
        };
        assert_eq!(default.carry(), Some(speakers.clone()));
        let mut unclaimed = DefaultSink {
            carried: Some(speakers.clone()),
            ..DefaultSink::default()
        };
        assert_eq!(unclaimed.carry(), Some(speakers));
        assert_eq!(DefaultSink::default().carry(), None);
    }

    /// The latency param is a sink's (input direction), in nanoseconds.
    #[test]
    fn latency_param_round_trips() {
        use spa::pod::Value;
        use spa::pod::deserialize::PodDeserializer;
        let bytes = latency_param(Duration::from_millis(198));
        let (_, value) = PodDeserializer::deserialize_any_from(&bytes).unwrap();
        let Value::Object(object) = value else {
            panic!("not an object: {value:?}");
        };
        assert_eq!(object.type_, spa::sys::SPA_TYPE_OBJECT_ParamLatency);
        assert_eq!(object.id, spa::sys::SPA_PARAM_Latency);
        let get = |key| {
            object
                .properties
                .iter()
                .find(|p| p.key == key)
                .map(|p| p.value.clone())
        };
        assert_eq!(
            get(spa::sys::SPA_PARAM_LATENCY_direction),
            Some(Value::Id(spa::utils::Id(spa::sys::SPA_DIRECTION_INPUT)))
        );
        for key in [
            spa::sys::SPA_PARAM_LATENCY_minNs,
            spa::sys::SPA_PARAM_LATENCY_maxNs,
        ] {
            assert_eq!(get(key), Some(Value::Long(198_000_000)));
        }
    }

    #[test]
    fn play_target_scales_with_quantum_and_clamps() {
        assert_eq!(play_target_frames(0), MIN_PLAY_BUFFER_FRAMES);
        assert_eq!(play_target_frames(256), MIN_PLAY_BUFFER_FRAMES);
        assert_eq!(play_target_frames(512), MIN_PLAY_BUFFER_FRAMES);
        assert_eq!(play_target_frames(1024), 2048);
        assert_eq!(play_target_frames(2048), 4096);
        assert_eq!(play_target_frames(8192), MAX_PLAY_BUFFER_FRAMES);
    }

    /// Drives the audio worker end-to-end through `SinkShared` -> Roc encode
    /// -> `Streams::deliver` -> Roc decode -> `PlayerShared` without PipeWire,
    /// verifying tone recovery and RT mute toggling.
    #[test]
    fn worker_streams_audio_through_ringbuffers() {
        let host_worker = Arc::new(WorkerState::default());
        let client_worker = Arc::new(WorkerState::default());

        let (to_host_tx, to_host_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let (to_client_tx, to_client_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let to_host_tx = Mutex::new(to_host_tx);
        let to_client_tx = Mutex::new(to_client_tx);

        let client_streams = Arc::new(
            Streams::new(Arc::new(move |peer: &str, body: &[u8]| {
                assert_eq!(peer, "host");
                let _ = to_host_tx.lock().unwrap().send(body.to_vec());
            }))
            .unwrap(),
        );
        let host_streams = Arc::new(
            Streams::new(Arc::new(move |peer: &str, body: &[u8]| {
                assert_eq!(peer, "client");
                let _ = to_client_tx.lock().unwrap().send(body.to_vec());
            }))
            .unwrap(),
        );
        client_streams.set_plan(Plan {
            send_to: vec!["host".into()],
            latency: Duration::from_millis(40),
            ..Plan::default()
        });
        host_streams.set_plan(Plan {
            receive_from: vec!["client".into()],
            latency: Duration::from_millis(40),
            ..Plan::default()
        });

        let receiver = host_streams.add_receiver("client").unwrap().unwrap();
        host_streams.set_output("client", &receiver, true);

        let sink_shared = Arc::new(SinkShared::new());
        sink_shared.streaming.store(true, Ordering::Release);
        client_worker.set_sink(Arc::clone(&sink_shared));

        let player_shared = Arc::new(PlayerShared::new(false));
        player_shared.streaming.store(true, Ordering::Release);
        host_worker.insert_player(
            "client".into(),
            Arc::clone(&receiver),
            Arc::clone(&player_shared),
        );

        let c_thread = {
            let (s, w) = (Arc::clone(&client_streams), Arc::clone(&client_worker));
            thread::spawn(move || worker_loop(&s, &w))
        };
        let h_thread = {
            let (s, w) = (Arc::clone(&host_streams), Arc::clone(&host_worker));
            thread::spawn(move || worker_loop(&s, &w))
        };

        // Feed ~1.2s of 440 Hz tone in 480-frame (10ms) quanta, forwarding
        // network packets in both directions and draining the playback ring
        // just like PipeWire's RT callback.
        let quantum = 480usize;
        let mut out_bytes = vec![0u8; quantum * FRAME_BYTES];
        let mut fader = Fader::new(1.0);
        let mut energy = 0.0f32;
        let mut measured_samples = 0usize;
        let mut in_bytes = vec![0u8; quantum * FRAME_BYTES];

        for chunk in 0..120usize {
            for i in 0..quantum {
                let t = (chunk * quantum + i) as f32 / FORMAT.rate as f32;
                let s = 0.5 * (std::f32::consts::TAU * 440.0 * t).sin();
                let b = s.to_le_bytes();
                in_bytes[i * FRAME_BYTES..i * FRAME_BYTES + 4].copy_from_slice(&b);
                in_bytes[i * FRAME_BYTES + 4..i * FRAME_BYTES + 8].copy_from_slice(&b);
            }
            assert_eq!(sink_shared.ring.push_le_bytes(&in_bytes), quantum);

            // Wait briefly for worker to encode and forward packets.
            thread::sleep(Duration::from_millis(5));
            for body in to_host_rx.try_iter() {
                host_streams.deliver("client", &body);
            }
            for body in to_client_rx.try_iter() {
                client_streams.deliver("host", &body);
            }

            player_shared.last_quantum.store(quantum, Ordering::Relaxed);
            // Wait until the worker has topped up at least one quantum.
            let deadline = Instant::now() + Duration::from_secs(1);
            while player_shared.ring.len_frames() < quantum && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            let popped = player_shared.ring.pop_to_le_bytes_with_fader(
                &mut out_bytes,
                quantum,
                &mut fader,
                1.0,
            );
            assert_eq!(popped, quantum);
            if chunk >= 60 {
                for b in out_bytes.as_chunks::<4>().0 {
                    let s = f32::from_le_bytes(*b);
                    energy += s * s;
                    measured_samples += 1;
                }
            }
        }

        let rms = (energy / measured_samples as f32).sqrt();
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.05, "rms {rms}");

        client_worker.stop();
        host_worker.stop();
        c_thread.join().unwrap();
        h_thread.join().unwrap();
    }
}
