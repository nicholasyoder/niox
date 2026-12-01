//! The audio streams an [`Engine`](crate::Engine) runs, apart from
//! PipeWire: one [`Sender`] per host this machine sends to and one
//! [`Receiver`] per client it's hearing from, and where each body goes.
//!
//! Shared between the PipeWire thread (which captures and plays) and
//! whoever delivers bodies arriving from the network, so everything here
//! takes `&self`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use niox_roc::{
    Channels, Clock, Context, DecoderConfig, EncoderConfig, Fec, Format, Resampler,
    ResamplerBackend, ResamplerProfile, Wire,
};
use tracing::{debug, info, warn};

use crate::diag::RateLimit;
use crate::pacer::{FecProfile, Pacer, fec_profile};
use crate::{Channel, Receiver, Sender};

/// Every stream's frame format: what the sink captures and players play.
/// PipeWire converts to and from whatever the graph runs at.
pub const FORMAT: Format = Format {
    rate: 48_000,
    channels: Channels::Stereo,
};

/// Audio per packet (902-byte packets; see ARCHITECTURE.md).
const PACKET_LENGTH: Duration = Duration::from_millis(5);

/// Every stream's resampler: SpeexDSP at medium quality, on both ends.
/// Through the 44.1 kHz wire and back, under 300 ppm of clock drift, it
/// measured 88 dB SNR (THD+N) on a 1 kHz tone and 78–81 dB on 12 kHz at
/// latency targets from 50ms to 200ms, with no transients. That's Roc's
/// default at those targets; it's pinned because for lower ones Roc picks
/// its builtin resampler, which measured about 50 dB, and a change in where
/// Roc draws that line shouldn't swap it in. The high profile bought 0–4 dB
/// for four times the CPU. (`niox-roc`'s `measure_quality` test; it also
/// shows why the 48 kHz wire isn't used.)
const RESAMPLER: Resampler = Resampler {
    backend: ResamplerBackend::Speex,
    profile: ResamplerProfile::Medium,
};

/// A pause in captured audio longer than this (past the end of the audio
/// last captured, so a large quantum isn't one) restarts the streams to the
/// hosts. PipeWire stops running the sink while nothing plays into it,
/// and a fresh RTP stream is something a receiver picks up cleanly, where
/// a stream that jumps ahead in time isn't.
pub(crate) const CAPTURE_GAP: Duration = Duration::from_millis(100);

/// Idle checks (one a second) a receiver may go with no sender before its
/// player is removed, and a player may wait for an output before that's
/// logged.
pub(crate) const IDLE_CHECKS: u32 = 5;

/// Idle checks with a sender connected before its latency is logged.
const LATENCY_REPORT: u32 = 3;

/// How far a host's playback delay moves before it's logged again.
const DELAY_LOG_STEP: Duration = Duration::from_millis(5);

/// How long a [`Fader`] takes to go between muted and full volume, so a
/// focus change doesn't click.
const FADE: Duration = Duration::from_millis(20);

/// Where outgoing bodies go: the peer's name and one `Subsystem::Audio`
/// body. Must never block.
pub type Out = Arc<dyn Fn(&str, &[u8]) + Send + Sync>;

/// Which streams to run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Hosts to send this machine's audio to. While there's at least one,
    /// a niox sink is the default output and everything played into it
    /// goes to each of them.
    pub send_to: Vec<String>,
    /// Clients whose audio to play here, once it arrives.
    pub receive_from: Vec<String>,
    /// Clients in `receive_from` to play at gain 0 (follow-focus mode's
    /// unfocused clients). Their audio is still received and decoded, so
    /// unmuting is immediate, with no new stream to pick up.
    pub muted: Vec<String>,
    /// The receivers' latency target.
    pub latency: Duration,
}

/// What happened to a body handed to [`Streams::deliver`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Delivered,
    /// Not for any stream in the plan (or unreadable); dropped.
    Dropped,
    /// The first body from a client in the plan: dropped, and the caller
    /// should make it a player ([`Streams::add_receiver`]).
    Want,
}

struct Playing {
    receiver: Arc<Receiver>,
    /// Whether the player is streaming into an output. Until it is, its
    /// decoder isn't read, so bodies for it are dropped and it isn't
    /// counted idle: with no output to play on, it waits for one rather
    /// than being remade by the client's next body every few seconds.
    output: bool,
    /// Consecutive idle checks with no sender connected.
    idle: u32,
    /// Consecutive idle checks with a sender connected.
    connected: u32,
    /// Consecutive idle checks waiting for an output.
    waiting: u32,
}

#[derive(Debug, Default)]
struct Diagnostics {
    deliver_drops: RateLimit,
    encode_errors: RateLimit,
    decode_errors: RateLimit,
}

impl Diagnostics {
    fn flush(&mut self, now: Instant) {
        if let Some(report) = self.deliver_drops.flush(now) {
            warn!(
                dropped = report.total,
                suppressed = report.suppressed,
                "dropped malformed or rejected audio bodies"
            );
        }
        if let Some(report) = self.encode_errors.flush(now) {
            warn!(
                dropped = report.total,
                suppressed = report.suppressed,
                "audio encoding failures occurred"
            );
        }
        if let Some(report) = self.decode_errors.flush(now) {
            warn!(
                dropped = report.total,
                suppressed = report.suppressed,
                "audio decoding failures occurred"
            );
        }
    }
}

/// One sending stream to a host: the Roc encoder and its outgoing packet pacer.
struct SendStream {
    sender: Sender,
    pacer: Mutex<Pacer>,
    has_pending: AtomicBool,
    profile: FecProfile,
}

impl SendStream {
    fn new(context: &Context, profile: FecProfile) -> Result<Self, crate::Error> {
        Ok(Self {
            sender: Sender::new(context, &encoder_config(profile.fec))?,
            pacer: Mutex::new(Pacer::new(profile.pacer)),
            has_pending: AtomicBool::new(false),
            profile,
        })
    }

    fn flush(&self, now: Instant, send: impl FnMut(&[u8])) -> bool {
        let mut pacer = lock(&self.pacer);
        pacer.flush(now, send);
        let pending = pacer.has_pending();
        self.has_pending.store(pending, Ordering::Release);
        pending
    }
}

pub(crate) struct Streams {
    context: Context,
    out: Out,
    plan: Mutex<Plan>,
    senders: Mutex<HashMap<Arc<str>, Arc<SendStream>>>,
    /// Each host's playback delay, as it last reported it. Kept apart
    /// from the senders, which a pause replaces.
    output_delays: Mutex<HashMap<String, Duration>>,
    /// When the sink last captured anything, and how much audio that was.
    #[cfg(test)]
    last_capture: Mutex<Option<(Instant, Duration)>>,
    receivers: Mutex<HashMap<String, Playing>>,
    /// Clients whose first bodies have asked for a receiver that hasn't
    /// been made yet, so each asks once.
    wanted: Mutex<HashSet<String>>,
    /// Rate-limited drop and encode/decode error counters; locked only on
    /// error paths and the once-a-second flush.
    diag: Mutex<Diagnostics>,
}

impl std::fmt::Debug for Streams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Streams")
            .field("plan", &*lock(&self.plan))
            .finish_non_exhaustive()
    }
}

pub(crate) fn encoder_config(fec: Fec) -> EncoderConfig {
    EncoderConfig {
        frame: FORMAT,
        // Not the 48 kHz wire: Roc's resampler glitches on it (see
        // `niox-roc`).
        wire: Wire::Pcm44k1,
        packet_length: PACKET_LENGTH,
        // Keep libroc's within-block interleaver disabled for RS8M; `Pacer`
        // handles cross-block repair pacing and quantum smoothing instead
        // (see `pacer.rs`).
        packet_interleaving: false,
        fec,
        clock: Clock::External,
        resampler: RESAMPLER,
    }
}

pub(crate) fn decoder_config(latency: Duration) -> DecoderConfig {
    DecoderConfig {
        frame: FORMAT,
        // Roc's receiver detects each block's dimensions itself.
        fec: Fec::default(),
        clock: Clock::External,
        target_latency: Some(latency),
        resampler: RESAMPLER,
    }
}

impl Streams {
    pub(crate) fn new(out: Out) -> Result<Self, crate::Error> {
        Ok(Self {
            context: crate::context()?,
            out,
            plan: Mutex::default(),
            senders: Mutex::default(),
            output_delays: Mutex::default(),
            #[cfg(test)]
            last_capture: Mutex::default(),
            receivers: Mutex::default(),
            wanted: Mutex::default(),
            diag: Mutex::default(),
        })
    }

    pub(crate) fn plan(&self) -> Plan {
        lock(&self.plan).clone()
    }

    /// Switches to `plan`, keeping the streams it still wants. Returns the
    /// clients whose players have to go (no longer in the plan, or made
    /// for a different latency).
    pub(crate) fn set_plan(&self, plan: Plan) -> Vec<String> {
        let old = std::mem::replace(&mut *lock(&self.plan), plan.clone());
        for peer in &plan.receive_from {
            match (old.muted.contains(peer), plan.muted.contains(peer)) {
                (false, true) => info!(peer, "muted a client's audio"),
                (true, false) if old.receive_from.contains(peer) => {
                    info!(peer, "unmuted a client's audio");
                }
                _ => {}
            }
        }
        let profile = fec_profile(plan.latency);
        {
            let mut senders = lock(&self.senders);
            senders.retain(|peer, stream| {
                plan.send_to.iter().any(|p| p == &**peer) && stream.profile == profile
            });
            lock(&self.output_delays).retain(|peer, _| plan.send_to.contains(peer));
            for peer in &plan.send_to {
                if !senders.contains_key(peer.as_str()) {
                    match SendStream::new(&self.context, profile) {
                        Ok(stream) => {
                            senders.insert(Arc::from(peer.as_str()), Arc::new(stream));
                        }
                        Err(e) => warn!(peer, "can't start an audio stream: {e}"),
                    }
                }
            }
        }
        lock(&self.wanted).clear();
        let mut receivers = lock(&self.receivers);
        let gone: Vec<String> = receivers
            .keys()
            .filter(|peer| old.latency != plan.latency || !plan.receive_from.contains(peer))
            .cloned()
            .collect();
        for peer in &gone {
            receivers.remove(peer);
        }
        gone
    }

    /// Hands a body from `peer` to its stream.
    pub(crate) fn deliver(&self, peer: &str, body: &[u8]) -> Delivery {
        let channel = match Channel::split(body) {
            Ok((channel, _)) => channel,
            Err(e) => {
                self.warn_deliver_drop(peer, &e);
                return Delivery::Dropped;
            }
        };
        let result = if channel == Channel::Delay {
            if !lock(&self.senders).contains_key(peer) {
                return Delivery::Dropped;
            }
            crate::parse_delay(body).map(|delay| {
                let old = lock(&self.output_delays).insert(peer.to_owned(), delay);
                if old.is_none_or(|old| old.abs_diff(delay) >= DELAY_LOG_STEP) {
                    debug!(
                        peer,
                        delay_ms = delay.as_millis(),
                        "a host's playback delay"
                    );
                }
            })
        } else if channel.to_sender() {
            let stream = lock(&self.senders).get(peer).cloned();
            match stream {
                Some(stream) => stream.sender.receive(body),
                None => return Delivery::Dropped,
            }
        } else {
            let receiver = lock(&self.receivers)
                .get(peer)
                .map(|p| p.output.then(|| Arc::clone(&p.receiver)));
            match receiver {
                Some(Some(receiver)) => receiver.receive(body),
                // A player waiting for an output.
                Some(None) => return Delivery::Dropped,
                None => {
                    // Decided under the plan lock, which `add_receiver`
                    // holds while it makes the receiver and clears the
                    // ask. Looking again under it keeps a body that missed
                    // the receiver from asking for one that now exists:
                    // that ask would be ignored and never cleared, so
                    // once the receiver went idle no body could ask again.
                    let plan = lock(&self.plan);
                    let wanted = plan.receive_from.iter().any(|p| p == peer)
                        && !lock(&self.receivers).contains_key(peer)
                        && lock(&self.wanted).insert(peer.to_owned());
                    return if wanted {
                        Delivery::Want
                    } else {
                        Delivery::Dropped
                    };
                }
            }
        };
        match result {
            Ok(()) => Delivery::Delivered,
            Err(e) => {
                self.warn_deliver_drop(peer, &e);
                Delivery::Dropped
            }
        }
    }

    fn warn_deliver_drop(&self, peer: &str, err: &crate::Error) {
        if let Some(report) = lock(&self.diag).deliver_drops.record(Instant::now()) {
            if report.suppressed > 0 {
                warn!(
                    peer,
                    dropped = report.total,
                    suppressed = report.suppressed,
                    "dropped audio body: {err}"
                );
            } else {
                warn!(peer, dropped = report.total, "dropped audio body: {err}");
            }
        } else {
            debug!(peer, "dropped audio body: {err}");
        }
    }

    /// Makes the receiver for a client that [`Streams::deliver`] asked
    /// for; `None` if it's no longer in the plan.
    pub(crate) fn add_receiver(&self, peer: &str) -> Result<Option<Arc<Receiver>>, crate::Error> {
        let plan = lock(&self.plan);
        if !plan.receive_from.iter().any(|p| p == peer) {
            return Ok(None);
        }
        let receiver = Arc::new(Receiver::new(&self.context, &decoder_config(plan.latency))?);
        lock(&self.receivers).insert(
            peer.to_owned(),
            Playing {
                receiver: Arc::clone(&receiver),
                output: false,
                idle: 0,
                connected: 0,
                waiting: 0,
            },
        );
        lock(&self.wanted).remove(peer);
        Ok(Some(receiver))
    }

    /// Whether `receiver` is still the one `peer`'s audio goes to.
    pub(crate) fn is_current(&self, peer: &str, receiver: &Arc<Receiver>) -> bool {
        lock(&self.receivers)
            .get(peer)
            .is_some_and(|p| Arc::ptr_eq(&p.receiver, receiver))
    }

    /// Records whether `receiver`, if it's still `peer`'s, is streaming
    /// into an output.
    pub(crate) fn set_output(&self, peer: &str, receiver: &Arc<Receiver>, output: bool) {
        if let Some(playing) = lock(&self.receivers)
            .get_mut(peer)
            .filter(|p| Arc::ptr_eq(&p.receiver, receiver))
        {
            playing.output = output;
        }
    }

    /// Forgets every receiver (their players are gone), so the next body
    /// from each client asks for a new one.
    pub(crate) fn clear_receivers(&self) {
        lock(&self.receivers).clear();
        lock(&self.wanted).clear();
    }

    /// Removes the receivers that have had no sender for [`IDLE_CHECKS`]
    /// calls in a row, returning their clients. Called once a second.
    /// Players waiting for an output stay, with a warning once they've
    /// waited [`IDLE_CHECKS`] calls.
    pub(crate) fn idle_check(&self) -> Vec<String> {
        let mut receivers = lock(&self.receivers);
        let mut gone = Vec::new();
        for (peer, playing) in receivers.iter_mut() {
            if !playing.output {
                playing.idle = 0;
                playing.connected = 0;
                playing.waiting += 1;
                if playing.waiting == IDLE_CHECKS {
                    warn!(
                        peer,
                        "no audio output to play a client's audio on; waiting for one"
                    );
                }
                continue;
            }
            playing.waiting = 0;
            if let Some(latency) = playing.receiver.connection() {
                playing.idle = 0;
                playing.connected += 1;
                // Once it has had a few seconds to settle.
                if playing.connected == LATENCY_REPORT
                    && let Some(latency) = latency
                {
                    info!(
                        peer,
                        latency_ms = latency.as_millis(),
                        "playing a client's audio"
                    );
                }
            } else {
                playing.connected = 0;
                playing.idle += 1;
                if playing.idle >= IDLE_CHECKS {
                    gone.push(peer.clone());
                }
            }
        }
        for peer in &gone {
            receivers.remove(peer);
        }
        drop(receivers);
        lock(&self.diag).flush(Instant::now());
        gone
    }

    /// Sends captured samples (interleaved, [`FORMAT`]) to every host,
    /// restarting encoders first if `gap` reports a capture pause longer than
    /// [`CAPTURE_GAP`]. Runs on the audio worker thread (never the RT thread).
    pub(crate) fn capture_frames(&self, samples: &[f32], gap: Option<Duration>) {
        self.capture_frames_at(samples, gap, Instant::now());
    }

    #[cfg(test)]
    pub(crate) fn capture(&self, samples: &[f32]) {
        self.capture_at(samples, Instant::now());
    }

    #[cfg(test)]
    fn capture_at(&self, samples: &[f32], now: Instant) {
        let length = Duration::from_secs_f64(
            (samples.len() / FORMAT.channels.count()) as f64 / f64::from(FORMAT.rate),
        );
        let gap = lock(&self.last_capture)
            .replace((now, length))
            .and_then(|(last, prev_len)| {
                let elapsed = now.saturating_duration_since(last);
                (elapsed > prev_len + CAPTURE_GAP).then(|| elapsed.saturating_sub(prev_len))
            });
        self.capture_frames_at(samples, gap, now);
    }

    fn capture_frames_at(&self, samples: &[f32], gap: Option<Duration>, now: Instant) {
        let snapshot: Vec<(Arc<str>, Arc<SendStream>)> = {
            let profile = fec_profile(lock(&self.plan).latency);
            let mut senders = lock(&self.senders);
            if let Some(gap) = gap {
                let gap_ms = gap.as_millis();
                info!(
                    gap_ms,
                    "audio capture resumed after {gap_ms}ms gap; restarting streams"
                );
                for (peer, stream) in senders.iter_mut() {
                    match SendStream::new(&self.context, profile) {
                        Ok(fresh) => *stream = Arc::new(fresh),
                        Err(e) => warn!(peer = %peer, "restarting audio stream after gap: {e}"),
                    }
                }
            }
            senders
                .iter()
                .map(|(peer, stream)| (Arc::clone(peer), Arc::clone(stream)))
                .collect()
        };
        for (peer, stream) in &snapshot {
            let mut pacer = lock(&stream.pacer);
            pacer.flush(now, |body| (self.out)(peer, body));
            let result = stream.sender.push(samples, |body| {
                pacer.enqueue(body, now, &mut |b| (self.out)(peer, b));
            });
            pacer.flush(now, |body| (self.out)(peer, body));
            stream
                .has_pending
                .store(pacer.has_pending(), Ordering::Release);
            drop(pacer);
            if let Err(e) = result {
                if let Some(report) = lock(&self.diag).encode_errors.record(now) {
                    if report.suppressed > 0 {
                        warn!(
                            peer = %peer,
                            dropped = report.total,
                            suppressed = report.suppressed,
                            "encoding audio failed: {e}"
                        );
                    } else {
                        warn!(
                            peer = %peer,
                            dropped = report.total,
                            "encoding audio failed: {e}"
                        );
                    }
                } else {
                    debug!(peer = %peer, "encoding audio failed: {e}");
                }
            }
        }
    }

    /// Emits any paced outgoing audio packets whose scheduled transmit time
    /// has arrived. Returns `true` if any sender still has packets waiting for
    /// a later tick. Runs on the audio worker thread.
    pub(crate) fn flush_paced(&self) -> bool {
        self.flush_paced_at(Instant::now())
    }

    pub(crate) fn flush_paced_at(&self, now: Instant) -> bool {
        let snapshot: Vec<(Arc<str>, Arc<SendStream>)> = {
            let senders = lock(&self.senders);
            senders
                .iter()
                .filter(|(_, stream)| stream.has_pending.load(Ordering::Acquire))
                .map(|(peer, stream)| (Arc::clone(peer), Arc::clone(stream)))
                .collect()
        };
        let mut any_pending = false;
        for (peer, stream) in &snapshot {
            if stream.flush(now, |body| (self.out)(peer, body)) {
                any_pending = true;
            }
        }
        any_pending
    }

    /// Whether any sender currently has paced packets waiting to be sent.
    pub(crate) fn has_paced(&self) -> bool {
        lock(&self.senders)
            .values()
            .any(|stream| stream.has_pending.load(Ordering::Acquire))
    }

    /// How long this machine's audio takes to be heard on the hosts:
    /// Roc's end-to-end latency, as the hosts' feedback last reported it,
    /// plus each host's playback delay once that's in. The longest, since
    /// a player into the niox sink has to wait for every host. `None`
    /// until Roc's latency is reported.
    pub(crate) fn send_latency(&self) -> Option<Duration> {
        let snapshot: Vec<(Arc<str>, Arc<SendStream>)> = lock(&self.senders)
            .iter()
            .map(|(peer, stream)| (Arc::clone(peer), Arc::clone(stream)))
            .collect();
        let delays = lock(&self.output_delays);
        snapshot
            .iter()
            .filter_map(|(peer, stream)| {
                let delay = delays.get(&**peer).copied().unwrap_or_default();
                Some(stream.sender.latency()?.saturating_add(delay))
            })
            .max()
    }

    /// Tells `peer` (a client) how long its audio takes from its
    /// receiver to this machine's output.
    pub(crate) fn report_delay(&self, peer: &str, delay: Duration) {
        (self.out)(peer, &crate::delay_body(delay));
    }

    /// The gain the plan gives `peer`'s audio: 0 if muted, else 1.
    pub(crate) fn gain(&self, peer: &str) -> f32 {
        if lock(&self.plan).muted.iter().any(|p| p == peer) {
            0.0
        } else {
            1.0
        }
    }

    /// Decodes `peer`'s next frames into `samples` (interleaved, [`FORMAT`])
    /// and sends the receiver's feedback back to `peer`. Runs on the audio
    /// worker thread; the PipeWire RT thread applies the mute fader.
    pub(crate) fn decode(&self, peer: &str, receiver: &Receiver, samples: &mut [f32]) {
        // Decoded even when muted, so the stream stays current.
        if let Err(e) = receiver.pop(samples, |body| (self.out)(peer, body)) {
            if let Some(report) = lock(&self.diag).decode_errors.record(Instant::now()) {
                if report.suppressed > 0 {
                    warn!(
                        peer,
                        dropped = report.total,
                        suppressed = report.suppressed,
                        "decoding audio failed: {e}"
                    );
                } else {
                    warn!(peer, dropped = report.total, "decoding audio failed: {e}");
                }
            } else {
                debug!(peer, "decoding audio failed: {e}");
            }
            samples.fill(0.0);
        }
    }

    /// Fills `samples` (interleaved, [`FORMAT`]) with `peer`'s audio at
    /// the plan's gain, faded by `fader`, sending the receiver's feedback
    /// back to it.
    #[cfg(test)]
    pub(crate) fn play(
        &self,
        peer: &str,
        receiver: &Receiver,
        fader: &mut Fader,
        samples: &mut [f32],
    ) {
        self.decode(peer, receiver, samples);
        fader.apply(samples, self.gain(peer));
    }
}

/// A player's gain, moving toward its target over [`FADE`] rather than
/// jumping.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Fader {
    gain: f32,
}

impl Fader {
    pub(crate) fn new(gain: f32) -> Self {
        Self { gain }
    }

    /// Advances the gain by one stereo frame toward `target` and returns the
    /// gain to apply to that frame.
    #[inline]
    pub(crate) fn next_frame(&mut self, target: f32) -> f32 {
        let step = 1.0 / (FADE.as_secs_f32() * FORMAT.rate as f32);
        if self.gain < target {
            self.gain = (self.gain + step).min(target);
        } else if self.gain > target {
            self.gain = (self.gain - step).max(target);
        }
        self.gain
    }

    /// Scales interleaved stereo `samples`, moving the gain toward
    /// `target` one step per frame.
    #[cfg(test)]
    pub(crate) fn apply(&mut self, samples: &mut [f32], target: f32) {
        for frame in samples.chunks_mut(2) {
            let gain = self.next_frame(target);
            if gain != 1.0 {
                for s in frame {
                    *s *= gain;
                }
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing here is left half-updated by a panic.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    /// Bodies from one machine, with who they're from.
    type Bodies = mpsc::Receiver<(String, Vec<u8>)>;

    /// Two machines' streams wired back to back: `client` sends to
    /// "host", `host` receives from "client".
    fn pair() -> (Arc<Streams>, Arc<Streams>, Bodies) {
        let (to_host, from_client) = mpsc::channel();
        let (to_client, from_host) = mpsc::channel::<(String, Vec<u8>)>();
        let to_host = Mutex::new(to_host);
        let to_client = Mutex::new(to_client);
        let client = Arc::new(
            Streams::new(Arc::new(move |peer: &str, body: &[u8]| {
                assert_eq!(peer, "host");
                lock(&to_host)
                    .send(("client".into(), body.to_vec()))
                    .unwrap();
            }))
            .unwrap(),
        );
        let host = Arc::new(
            Streams::new(Arc::new(move |peer: &str, body: &[u8]| {
                assert_eq!(peer, "client");
                let _ = lock(&to_client).send(("host".into(), body.to_vec()));
            }))
            .unwrap(),
        );
        client.set_plan(Plan {
            send_to: vec!["host".into()],
            latency: Duration::from_millis(50),
            ..Plan::default()
        });
        host.set_plan(Plan {
            receive_from: vec!["client".into()],
            latency: Duration::from_millis(50),
            ..Plan::default()
        });
        // Feedback from the host goes straight back to the client.
        let feedback = {
            let client = Arc::clone(&client);
            std::thread::spawn(move || {
                for (peer, body) in from_host {
                    client.deliver(&peer, &body);
                }
            })
        };
        drop(feedback);
        (client, host, from_client)
    }

    fn tone(chunk: usize) -> Vec<f32> {
        (0..480)
            .flat_map(|i| {
                let t = (chunk * 480 + i) as f32 / FORMAT.rate as f32;
                let s = 0.5 * (std::f32::consts::TAU * 440.0 * t).sin();
                [s, s]
            })
            .collect()
    }

    #[test]
    fn a_tone_reaches_a_receiver_made_on_demand() {
        let (client, host, from_client) = pair();
        let start = Instant::now();
        let mut receiver = None;
        let mut out = vec![0f32; 960];
        let mut energy = 0.0;
        let mut wants = 0;
        let mut fader = Fader::new(1.0);
        for chunk in 0..200 {
            client.capture_at(
                &tone(chunk),
                start + Duration::from_millis(10 * chunk as u64),
            );
            for (peer, body) in from_client.try_iter() {
                if host.deliver(&peer, &body) == Delivery::Want {
                    wants += 1;
                    receiver = streaming(&host, &peer);
                }
            }
            if let Some(receiver) = &receiver {
                host.play("client", receiver, &mut fader, &mut out);
                if chunk >= 100 {
                    energy += out.iter().map(|s| s * s).sum::<f32>();
                }
            }
        }
        assert_eq!(wants, 1, "one receiver asked for");
        let rms = (energy / (100.0 * 960.0)).sqrt();
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.05, "rms {rms}");
        assert!(host.idle_check().is_empty());
    }

    #[test]
    fn bodies_outside_the_plan_are_dropped() {
        let (client, host, from_client) = pair();
        client.capture(&tone(0));
        let (_, body) = from_client.try_iter().next().unwrap();
        assert_eq!(host.deliver("stranger", &body), Delivery::Dropped);
        assert_eq!(host.deliver("client", &[]), Delivery::Dropped);
        assert_eq!(host.deliver("client", &[99, 1]), Delivery::Dropped);
        // Asked for once, however many arrive before it's made.
        assert_eq!(host.deliver("client", &body), Delivery::Want);
        assert_eq!(host.deliver("client", &body), Delivery::Dropped);
        // Feedback for a sender that doesn't exist.
        assert_eq!(
            host.deliver("client", &[Channel::Feedback as u8, 0]),
            Delivery::Dropped
        );
    }

    #[test]
    fn plan_changes_drop_what_isnt_wanted() {
        let (_client, host, _) = pair();
        assert!(host.add_receiver("stranger").unwrap().is_none());

        // Same latency, same client: kept.
        let first = host.add_receiver("client").unwrap().unwrap();
        let mut plan = host.plan();
        plan.send_to = vec!["other-host".into()];
        assert!(host.set_plan(plan.clone()).is_empty());
        assert!(host.is_current("client", &first));
        // A new latency remakes it.
        plan.latency = Duration::from_millis(80);
        assert_eq!(host.set_plan(plan.clone()), vec!["client".to_owned()]);
        assert!(!host.is_current("client", &first));
        let second = host.add_receiver("client").unwrap().unwrap();
        assert!(host.is_current("client", &second));
        host.clear_receivers();
        assert!(!host.is_current("client", &second));
        host.add_receiver("client").unwrap().unwrap();
        // So does dropping the client.
        plan.receive_from.clear();
        assert_eq!(host.set_plan(plan), vec!["client".to_owned()]);
    }

    /// A receiver for `peer` whose player is streaming into an output.
    fn streaming(host: &Streams, peer: &str) -> Option<Arc<Receiver>> {
        let receiver = host.add_receiver(peer).unwrap()?;
        host.set_output(peer, &receiver, true);
        Some(receiver)
    }

    #[test]
    fn idle_receivers_are_removed() {
        let (_client, host, _) = pair();
        streaming(&host, "client").unwrap();
        for _ in 1..IDLE_CHECKS {
            assert!(host.idle_check().is_empty());
        }
        assert_eq!(host.idle_check(), vec!["client".to_owned()]);
        assert!(host.idle_check().is_empty());
    }

    /// With no output to play on, a player waits for one: it isn't
    /// removed as idle, so the client's bodies don't remake it, and they're
    /// dropped until it streams.
    #[test]
    fn a_player_waits_for_an_output() {
        let (client, host, from_client) = pair();
        client.capture(&tone(0));
        let (_, body) = from_client.try_iter().next().unwrap();
        assert_eq!(host.deliver("client", &body), Delivery::Want);
        let receiver = host.add_receiver("client").unwrap().unwrap();
        for _ in 0..3 * IDLE_CHECKS {
            assert_eq!(host.deliver("client", &body), Delivery::Dropped);
            assert!(host.idle_check().is_empty());
        }
        assert!(host.is_current("client", &receiver));
        // An output appears: bodies go through, and with no sender it's
        // idle as usual.
        host.set_output("client", &receiver, true);
        assert_eq!(host.deliver("client", &body), Delivery::Delivered);
        for _ in 1..IDLE_CHECKS {
            assert!(host.idle_check().is_empty());
        }
        assert_eq!(host.idle_check(), vec!["client".to_owned()]);
        // A receiver that's been replaced isn't changed.
        let other = host.add_receiver("client").unwrap().unwrap();
        host.set_output("client", &receiver, true);
        assert_eq!(host.deliver("client", &body), Delivery::Dropped);
        assert!(host.is_current("client", &other));
    }

    /// Bodies keep arriving (on the channel reader's thread) while the
    /// receiver they asked for is made: once it's removed as idle, the
    /// client's next body still asks for a new one.
    #[test]
    fn a_client_is_heard_again_after_going_quiet() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

        let (client, host, from_client) = pair();
        client.capture(&tone(0));
        let (_, body) = from_client.try_iter().next().unwrap();
        for round in 0..50 {
            assert_eq!(
                host.deliver("client", &body),
                Delivery::Want,
                "round {round}"
            );
            let stop = Arc::new(AtomicBool::new(false));
            let delivered = Arc::new(AtomicU32::new(0));
            let reader = {
                let (host, body) = (Arc::clone(&host), body.clone());
                let (stop, delivered) = (Arc::clone(&stop), Arc::clone(&delivered));
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        host.deliver("client", &body);
                        delivered.fetch_add(1, Ordering::Relaxed);
                    }
                })
            };
            while delivered.load(Ordering::Relaxed) < 10 {
                std::thread::yield_now();
            }
            streaming(&host, "client").unwrap();
            stop.store(true, Ordering::Relaxed);
            reader.join().unwrap();
            // Nothing played, so no sender ever connects.
            for _ in 1..IDLE_CHECKS {
                assert!(host.idle_check().is_empty());
            }
            assert_eq!(host.idle_check(), vec!["client".to_owned()]);
        }
    }

    /// A host's playback delay adds to what the client takes Roc's
    /// latency to be, and outlasts a pause's fresh streams.
    #[test]
    fn a_hosts_playback_delay_counts() {
        let (client, host, from_client) = pair();
        let mut receiver = None;
        let mut out = vec![0f32; 960];
        let mut fader = Fader::new(1.0);
        let mut chunk = 0;
        // Roc's latency comes from wall-clock timestamps, so the audio is
        // paced in real time until the client has it.
        let mut stream_until = |what: &str, done: &dyn Fn(Duration) -> bool| {
            let start = Instant::now();
            loop {
                client.capture(&tone(chunk));
                chunk += 1;
                for (peer, body) in from_client.try_iter() {
                    if host.deliver(&peer, &body) == Delivery::Want {
                        receiver = streaming(&host, &peer);
                    }
                }
                if let Some(receiver) = &receiver {
                    host.play("client", receiver, &mut fader, &mut out);
                }
                if let Some(latency) = client.send_latency().filter(|&l| done(l)) {
                    return latency;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let roc = stream_until("no latency", &|_| true);

        // The pair's feedback runs on a thread of its own.
        let delay = Duration::from_millis(250);
        host.report_delay("client", delay);
        let both = stream_until("no delay", &|l| l > roc + delay / 2);
        // Roc's latency wanders a little as it's re-reported.
        assert!(
            both.abs_diff(roc + delay) < Duration::from_millis(50),
            "{both:?} for {roc:?} + {delay:?}"
        );

        // A pause restarts the stream, and the delay counts again as soon
        // as Roc's latency is back.
        std::thread::sleep(2 * CAPTURE_GAP);
        let resumed = stream_until("no latency after a pause", &|_| true);
        assert!(resumed > delay, "{resumed:?}");

        // A delay from a host the client doesn't send to is dropped.
        assert_eq!(
            client.deliver("other-host", &crate::delay_body(delay)),
            Delivery::Dropped
        );
        // And dropping the host forgets it.
        client.set_plan(Plan::default());
        assert!(lock(&client.output_delays).is_empty());
    }

    #[test]
    fn faders_ramp_without_jumping() {
        let frames = (FADE.as_secs_f32() * FORMAT.rate as f32) as usize;
        let mut fader = Fader::new(1.0);
        let mut ones = vec![1.0f32; 2 * frames];
        fader.apply(&mut ones, 0.0);
        // Both channels of a frame get the same gain, and it falls a step
        // a frame, reaching 0 at the end of the fade.
        for frame in ones.chunks(2) {
            assert_eq!(frame[0], frame[1]);
        }
        for pair in ones.windows(2) {
            assert!(pair[0] - pair[1] < 2.0 / frames as f32);
        }
        assert!(ones[ones.len() - 1].abs() < 1e-3);
        let mut more = vec![1.0f32; 20];
        fader.apply(&mut more, 0.0);
        assert!(more.iter().all(|&s| s == 0.0));
        // And back up.
        let mut ones = vec![1.0f32; 2 * frames + 20];
        fader.apply(&mut ones, 1.0);
        assert!(ones[0] < 0.01);
        assert!(ones[2 * frames..].iter().all(|&s| s == 1.0));
        assert_eq!(fader, Fader::new(1.0));
    }

    /// Two clients' streams into one host, and how loud each plays there.
    #[test]
    fn muted_clients_stay_decoded_and_silent() {
        let (to_host, from_clients) = mpsc::channel::<(String, Vec<u8>)>();
        let client = |name: &'static str| {
            let to_host = Mutex::new(to_host.clone());
            let streams = Streams::new(Arc::new(move |_: &str, body: &[u8]| {
                lock(&to_host).send((name.into(), body.to_vec())).unwrap();
            }))
            .unwrap();
            streams.set_plan(Plan {
                send_to: vec!["host".into()],
                latency: Duration::from_millis(50),
                ..Plan::default()
            });
            streams
        };
        let (a, b) = (client("a"), client("b"));
        let host = Streams::new(Arc::new(|_: &str, _: &[u8]| {})).unwrap();
        let mut plan = Plan {
            receive_from: vec!["a".into(), "b".into()],
            muted: vec!["b".into()],
            latency: Duration::from_millis(50),
            ..Plan::default()
        };
        host.set_plan(plan.clone());
        let start = Instant::now();
        let mut players: HashMap<String, (Arc<Receiver>, Fader)> = HashMap::new();
        let mut out = vec![0f32; 960];
        let mut run = |chunks: std::ops::Range<usize>| {
            let mut energy: HashMap<String, f32> = HashMap::new();
            for chunk in chunks.clone() {
                let at = start + Duration::from_millis(10 * chunk as u64);
                a.capture_at(&tone(chunk), at);
                b.capture_at(&tone(chunk), at);
                for (peer, body) in from_clients.try_iter() {
                    if host.deliver(&peer, &body) == Delivery::Want {
                        let receiver = streaming(&host, &peer).unwrap();
                        let fader = Fader::new(host.gain(&peer));
                        players.insert(peer, (receiver, fader));
                    }
                }
                for (peer, (receiver, fader)) in &mut players {
                    host.play(peer, receiver, fader, &mut out);
                    if chunk >= chunks.start + 50 {
                        *energy.entry(peer.clone()).or_default() +=
                            out.iter().map(|s| s * s).sum::<f32>();
                    }
                }
            }
            let n = ((chunks.len() - 50) * 960) as f32;
            let rms = |p: &str| (energy.get(p).copied().unwrap_or_default() / n).sqrt();
            (rms("a"), rms("b"), players.len())
        };
        let full = 0.5 / 2f32.sqrt();
        let (ra, rb, playing) = run(0..150);
        assert!((ra - full).abs() < 0.05, "a {ra}");
        assert_eq!(rb, 0.0, "b is muted");
        assert_eq!(playing, 2, "a muted client still has its player");

        // Focus moves to b: the same receivers, the gains swapped.
        plan.muted = vec!["a".into()];
        assert!(host.set_plan(plan).is_empty());
        let (ra, rb, _) = run(150..300);
        assert_eq!(ra, 0.0, "a is muted");
        assert!((rb - full).abs() < 0.05, "b {rb}");
    }

    #[test]
    fn a_pause_restarts_the_stream() {
        let (client, host, from_client) = pair();
        let start = Instant::now();
        let mut receiver = None;
        let mut out = vec![0f32; 960];
        let mut fader = Fader::new(1.0);
        let mut feed = |chunk: usize, at: Instant| {
            client.capture_at(&tone(chunk), at);
            for (peer, body) in from_client.try_iter() {
                if host.deliver(&peer, &body) == Delivery::Want {
                    receiver = streaming(&host, &peer);
                }
            }
            if let Some(receiver) = &receiver {
                host.play("client", receiver, &mut fader, &mut out);
            }
            out.iter().map(|s| s * s).sum::<f32>()
        };
        for chunk in 0..100 {
            feed(chunk, start + Duration::from_millis(10 * chunk as u64));
        }
        // Ten seconds of nothing, then the tone again: it plays.
        let later = start + Duration::from_secs(11);
        let mut energy = 0.0;
        for chunk in 0..150 {
            let e = feed(
                100 + chunk,
                later + Duration::from_millis(10 * chunk as u64),
            );
            if chunk >= 100 {
                energy += e;
            }
        }
        let rms = (energy / (50.0 * 960.0)).sqrt();
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.05, "rms {rms}");
    }

    /// The SSRCs of the source packets among `bodies`: one per stream.
    fn ssrcs(bodies: &Bodies) -> HashSet<[u8; 4]> {
        bodies
            .try_iter()
            .filter(|(_, body)| body[0] == Channel::Source as u8)
            .map(|(_, body)| body[9..13].try_into().unwrap())
            .collect()
    }

    /// PipeWire may run the sink at a quantum longer than [`CAPTURE_GAP`]:
    /// audio captured that far apart, but back to back, is one stream.
    #[test]
    fn a_large_quantum_is_not_a_pause() {
        let (client, _host, from_client) = pair();
        let start = Instant::now();
        // 8160 frames, 170ms.
        let quantum: Vec<f32> = (0..17).flat_map(tone).collect();
        let length = Duration::from_millis(170);
        for n in 0..10 {
            client.capture_at(&quantum, start + length * n);
        }
        let first = ssrcs(&from_client);
        assert_eq!(first.len(), 1, "{first:?}");
        // A real pause after one still restarts it.
        client.capture_at(&quantum, start + length * 11 + CAPTURE_GAP);
        let second = ssrcs(&from_client);
        assert_eq!(second.len(), 1, "{second:?}");
        assert_ne!(first, second);
    }

    #[test]
    fn malformed_bodies_increment_drop_counter() {
        let (_client, host, _) = pair();
        assert_eq!(host.deliver("client", &[]), Delivery::Dropped);
        assert_eq!(host.deliver("client", &[99, 1]), Delivery::Dropped);
        assert_eq!(lock(&host.diag).deliver_drops.total(), 2);
    }

    #[test]
    fn latency_change_rebuilds_sender_fec_profile() {
        let (client, _, _) = pair();
        client.set_plan(Plan {
            send_to: vec!["host".into()],
            latency: Duration::from_millis(200),
            ..Plan::default()
        });
        let first = Arc::clone(lock(&client.senders).get("host").unwrap());
        assert_eq!(first.profile, fec_profile(Duration::from_millis(200)));

        // Staying in the same FEC tier keeps the existing sender.
        client.set_plan(Plan {
            send_to: vec!["host".into()],
            latency: Duration::from_millis(250),
            ..Plan::default()
        });
        let same = Arc::clone(lock(&client.senders).get("host").unwrap());
        assert!(Arc::ptr_eq(&first, &same));

        // Crossing into a lower-latency FEC tier rebuilds it.
        client.set_plan(Plan {
            send_to: vec!["host".into()],
            latency: Duration::from_millis(100),
            ..Plan::default()
        });
        let rebuilt = Arc::clone(lock(&client.senders).get("host").unwrap());
        assert!(!Arc::ptr_eq(&first, &rebuilt));
        assert_eq!(rebuilt.profile, fec_profile(Duration::from_millis(100)));
    }

    /// Runs `client -> host` through `Streams` with realistic 1024-frame
    /// (21.33 ms) PipeWire capture quanta and 2 ms worker pacing ticks,
    /// dropping every packet emitted during `[drop_start_ms, drop_start_ms + burst_ms)`.
    /// Returns `(silent_1ms_gaps, max_packets_per_tick)`.
    fn simulate_streams_burst(
        latency: Duration,
        drop_start_ms: u64,
        burst_ms: u64,
    ) -> (usize, usize) {
        let (to_host, from_client) = mpsc::channel();
        let to_host = Mutex::new(to_host);
        let client = Arc::new(
            Streams::new(Arc::new(move |_: &str, body: &[u8]| {
                lock(&to_host).send(body.to_vec()).unwrap();
            }))
            .unwrap(),
        );
        let host_to_client = Arc::clone(&client);
        let host = Arc::new(
            Streams::new(Arc::new(move |_: &str, body: &[u8]| {
                host_to_client.deliver("host", body);
            }))
            .unwrap(),
        );
        client.set_plan(Plan {
            send_to: vec!["host".into()],
            latency,
            ..Plan::default()
        });
        host.set_plan(Plan {
            receive_from: vec!["client".into()],
            latency,
            ..Plan::default()
        });

        let start = Instant::now();
        let mut receiver = None;
        let mut fader = Fader::new(1.0);
        let mut out = vec![0f32; 96 * 2]; // 2ms stereo
        let mut decoded = Vec::new();
        let mut captured_frames = 0usize;
        let mut pending_frames = 0usize;
        let mut max_tick_packets = 0usize;

        for ms in (0..2600u64).step_by(2) {
            let now = start + Duration::from_millis(ms);
            pending_frames += 96; // 2ms at 48 kHz
            if pending_frames >= 1024 {
                let take = 1024;
                pending_frames -= take;
                let samples: Vec<f32> = (captured_frames..captured_frames + take)
                    .flat_map(|i| {
                        let t = i as f32 / FORMAT.rate as f32;
                        let l = 0.5 * (std::f32::consts::TAU * 440.0 * t).sin();
                        let r = 0.5 * (std::f32::consts::TAU * 880.0 * t).sin();
                        [l, r]
                    })
                    .collect();
                captured_frames += take;
                client.capture_frames_at(&samples, None, now);
            } else {
                client.flush_paced_at(now);
            }

            let in_burst = ms >= drop_start_ms && ms < drop_start_ms + burst_ms;
            let mut tick_packets = 0usize;
            for body in from_client.try_iter() {
                if body.first().copied() != Some(Channel::Report as u8) {
                    tick_packets += 1;
                }
                if !in_burst && host.deliver("client", &body) == Delivery::Want {
                    receiver = streaming(&host, "client");
                }
            }
            max_tick_packets = max_tick_packets.max(tick_packets);

            if let Some(receiver) = &receiver {
                host.play("client", receiver, &mut fader, &mut out);
                if ms >= 1000 {
                    decoded.extend_from_slice(&out);
                }
            }
        }

        let gaps = decoded
            .chunks(96)
            .filter(|c| (c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).sqrt() < 0.05)
            .count();
        (gaps, max_tick_packets)
    }

    #[test]
    fn burst_packet_loss_recovers_across_fec_block_phases() {
        // Sweep phases across the full 90ms RS8M(18, 10) FEC block: a 40ms
        // total outage (dropping both source and repair packets) recovers with
        // zero audio dropouts at every phase, and peak emission stays <= 2
        // audio packets per 2ms worker tick.
        for phase in 0..6u64 {
            let (gaps, max_pkts) =
                simulate_streams_burst(Duration::from_millis(200), 1500 + phase * 15, 40);
            assert!(
                max_pkts <= 2,
                "phase {phase}: expected paced burst <= 2 packets, got {max_pkts}"
            );
            assert_eq!(gaps, 0, "phase {phase}: 40ms burst caused {gaps}ms of gaps");
        }
    }

    #[test]
    fn lower_latency_fec_profile_recovers_burst_loss_within_budget() {
        // At 100ms latency, RS8M(8, 5) fits inside the budget and recovers
        // 20ms burst outages across block phases.
        for phase in 0..4u64 {
            let (gaps, max_pkts) =
                simulate_streams_burst(Duration::from_millis(100), 1500 + phase * 10, 20);
            assert!(
                max_pkts <= 2,
                "phase {phase}: expected paced burst <= 2 packets, got {max_pkts}"
            );
            assert_eq!(gaps, 0, "phase {phase}: 20ms burst caused {gaps}ms of gaps");
        }
    }
}
