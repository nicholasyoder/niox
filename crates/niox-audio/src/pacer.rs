//! Latency-aware FEC sizing and outgoing audio packet pacing.
//!
//! Two properties of libroc 0.4's networkless encoder create bursts that hurt
//! short LAN/Wi-Fi burst-loss recovery:
//!
//! 1. **Repair bursts**: at the end of every FEC block, Roc emits all repair
//!    packets (10 packets for default `RS8M(18, 10)`) back-to-back in the same
//!    `push_frame` call as the block's last source packet. Even a 5 ms network
//!    fade that lands on that instant wipes out all 10 repair packets plus at
//!    least one source packet, making the block unrecoverable.
//! 2. **PipeWire quantum bursts**: a typical 1024-frame (21.3 ms) PipeWire
//!    capture quantum produces 4–5 source packets in one `push_frame` call. A
//!    brief fade during that send drops the entire quantum at once.
//!
//! (libroc 0.4's built-in `packet_interleaving` does not solve this for RS8M:
//! it shuffles packets only *within* a single FEC block and flushes almost the
//! whole block plus all repairs at the block boundary — up to 28 packets in one
//! burst — which adds a full block of latency and worsens burst-loss dropouts.)
//!
//! [`Pacer`] instead smooths outgoing audio into a steady stream:
//!
//! - Source packets from a multi-packet capture quantum are spaced at
//!   the packet length (5 ms), capped so large
//!   power-saving quanta cannot build unbounded delay.
//! - Repair packets for block `k` are paced after block `k`'s last source
//!   packet across the start of block `k + 1`, interleaving block `k`'s
//!   repairs with block `k + 1`'s source packets on the wire and capping peak
//!   transmission at ~2 packets per 5 ms tick.
//! - Control (RTCP) packets bypass pacing immediately so Roc's RTT and latency
//!   measurements stay accurate.
//!
//! [`fec_profile`] also scales the `RS8M` block size with the configured
//! latency target so repair packets always arrive with headroom inside the
//! budget (Roc's receiver auto-detects block dimensions from the FECFRAME
//! headers, so this stays wire-compatible with older hosts).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use niox_roc::Fec;

use crate::Channel;

/// Target audio duration per wire packet (matches `streams::PACKET_LENGTH`).
const PACKET_STEP: Duration = Duration::from_millis(5);

/// Assumed latency target when a [`Plan`](crate::Plan) leaves `latency` at
/// zero (Roc's own default).
const DEFAULT_LATENCY: Duration = Duration::from_millis(200);

/// Upper bound on queued packets per channel in a [`Pacer`]. Prevents
/// unbounded growth if a caller pushes far ahead of wall-clock time without
/// flushing; excess oldest packets are emitted immediately.
const MAX_QUEUED_PER_CHANNEL: usize = 64;

/// Pacing intervals and delay bounds for one [`Pacer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PacerConfig {
    /// Minimum spacing between consecutive source packets.
    pub source_step: Duration,
    /// Maximum time a source packet may be delayed past `now`.
    pub max_source_delay: Duration,
    /// Delay between a block's last source packet and its first repair packet,
    /// separating a block's repairs from its own source tail so boundary-
    /// straddling bursts hit fewer packets of the same block.
    pub repair_start_delay: Duration,
    /// Spacing between consecutive repair packets within a block. Zero
    /// disables repair pacing.
    pub repair_step: Duration,
    /// Maximum time a repair packet may be delayed past `now`.
    pub max_repair_delay: Duration,
}

/// FEC block dimensions and pacing parameters chosen for a latency target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FecProfile {
    pub fec: Fec,
    pub pacer: PacerConfig,
}

/// Picks an `RS8M` block size and pacing schedule that fits inside `latency`
/// with jitter headroom while maximizing burst-loss recovery.
///
/// A zero `latency` means "use Roc's default (200 ms)".
pub(crate) fn fec_profile(latency: Duration) -> FecProfile {
    let latency = if latency.is_zero() {
        DEFAULT_LATENCY
    } else {
        latency
    };
    let (source, repair, repair_start_delay, repair_step, source_cap_ms): (
        u32,
        u32,
        Duration,
        Duration,
        u64,
    ) = if latency >= Duration::from_millis(180) {
        // Default 200 ms tier: 90 ms block + 15 ms separation + 45 ms repair
        // spread = 145 ms last-repair arrival (55 ms headroom at 200 ms),
        // 45–50 ms burst recovery across all block phases.
        (18, 10, Duration::from_millis(15), PACKET_STEP, 40)
    } else if latency >= Duration::from_millis(130) {
        // 130–179 ms tier: 60 ms block + 15 ms separation + 35 ms repair
        // spread = 105 ms last-repair arrival (45 ms headroom at 150 ms).
        (12, 8, Duration::from_millis(15), PACKET_STEP, 30)
    } else if latency >= Duration::from_millis(80) {
        // 80–129 ms tier: 40 ms block + 10 ms separation + 20 ms repair
        // spread = 65 ms last-repair arrival (35 ms headroom at 100 ms).
        (8, 5, Duration::from_millis(10), PACKET_STEP, 25)
    } else if latency >= Duration::from_millis(50) {
        // 50–79 ms tier: 30 ms block + 10 ms separation + 10 ms repair
        // spread = 45 ms last-repair arrival (15 ms headroom at 60 ms).
        (6, 3, Duration::from_millis(10), PACKET_STEP, 15)
    } else {
        // Sub-50 ms tier: 20 ms block, unpaced repairs so FEC still finishes
        // inside a tight budget.
        (4, 2, Duration::ZERO, Duration::ZERO, 10)
    };
    let max_source_delay = Duration::from_millis(source_cap_ms).min(latency / 4);
    let repair_spread =
        repair_start_delay.saturating_add(repair_step.saturating_mul(repair.saturating_sub(1)));
    let max_repair_delay = max_source_delay.saturating_add(repair_spread);
    FecProfile {
        fec: Fec::Rs8m { source, repair },
        pacer: PacerConfig {
            source_step: PACKET_STEP,
            max_source_delay,
            repair_start_delay,
            repair_step,
            max_repair_delay,
        },
    }
}

struct QueuedPacket {
    due: Instant,
    body: Vec<u8>,
}

/// Smoothly paces outgoing source and repair bodies for one sending stream.
///
/// Both queues stay strictly ordered by `due`, so enqueuing and flushing are
/// `O(1)` per packet and recycle buffers to avoid steady-state allocations.
pub(crate) struct Pacer {
    config: PacerConfig,
    source_queue: VecDeque<QueuedPacket>,
    repair_queue: VecDeque<QueuedPacket>,
    free_bufs: Vec<Vec<u8>>,
    next_source_due: Option<Instant>,
    last_source_due: Option<Instant>,
    last_repair_due: Option<Instant>,
}

impl Pacer {
    pub(crate) fn new(config: PacerConfig) -> Self {
        Self {
            config,
            source_queue: VecDeque::new(),
            repair_queue: VecDeque::new(),
            free_bufs: Vec::new(),
            next_source_due: None,
            last_source_due: None,
            last_repair_due: None,
        }
    }

    /// True if any source or repair packet is waiting to be sent.
    pub(crate) fn has_pending(&self) -> bool {
        !self.source_queue.is_empty() || !self.repair_queue.is_empty()
    }

    /// Accepts one body produced by [`crate::Sender::push`] at `now`.
    ///
    /// Control (RTCP) bodies and packets due immediately on an empty queue are
    /// passed directly to `send` without buffering.
    pub(crate) fn enqueue(&mut self, body: &[u8], now: Instant, send: &mut impl FnMut(&[u8])) {
        match body
            .first()
            .copied()
            .and_then(|b| Channel::try_from(b).ok())
        {
            Some(Channel::Source) => self.enqueue_source(body, now, send),
            Some(Channel::Repair) => self.enqueue_repair(body, now, send),
            // RTCP reports (and anything unexpected) bypass pacing so Roc's
            // latency and clock measurements are never skewed.
            _ => send(body),
        }
    }

    fn enqueue_source(&mut self, body: &[u8], now: Instant, send: &mut impl FnMut(&[u8])) {
        let cap = now + self.config.max_source_delay;
        let due = self.next_source_due.unwrap_or(now).max(now).min(cap);
        self.last_source_due = Some(due);
        self.next_source_due = Some(due + self.config.source_step);

        if due <= now && self.source_queue.is_empty() {
            send(body);
            return;
        }
        self.push_source(due, body, send);
    }

    fn enqueue_repair(&mut self, body: &[u8], now: Instant, send: &mut impl FnMut(&[u8])) {
        let src_tail = self.last_source_due.unwrap_or(now).max(now);
        let first_due = src_tail + self.config.repair_start_delay;
        let next_due = self
            .last_repair_due
            .map_or(first_due, |prev| prev + self.config.repair_step);
        let cap = now + self.config.max_repair_delay;
        let due = first_due.max(next_due).min(cap);
        self.last_repair_due = Some(due);

        if due <= now && self.repair_queue.is_empty() {
            send(body);
            return;
        }
        self.push_repair(due, body, send);
    }

    fn push_source(&mut self, due: Instant, body: &[u8], send: &mut impl FnMut(&[u8])) {
        while self.source_queue.len() >= MAX_QUEUED_PER_CHANNEL {
            if let Some(old) = self.source_queue.pop_front() {
                send(&old.body);
                self.recycle(old.body);
            }
        }
        let buf = self.copy_body(body);
        self.source_queue.push_back(QueuedPacket { due, body: buf });
    }

    fn push_repair(&mut self, due: Instant, body: &[u8], send: &mut impl FnMut(&[u8])) {
        while self.repair_queue.len() >= MAX_QUEUED_PER_CHANNEL {
            if let Some(old) = self.repair_queue.pop_front() {
                send(&old.body);
                self.recycle(old.body);
            }
        }
        let buf = self.copy_body(body);
        self.repair_queue.push_back(QueuedPacket { due, body: buf });
    }

    fn copy_body(&mut self, body: &[u8]) -> Vec<u8> {
        let mut buf = self.free_bufs.pop().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(body);
        buf
    }

    fn recycle(&mut self, mut buf: Vec<u8>) {
        if self.free_bufs.len() < MAX_QUEUED_PER_CHANNEL * 2 {
            buf.clear();
            self.free_bufs.push(buf);
        }
    }

    /// Sends every queued packet whose scheduled time is `<= now`, in
    /// chronological order.
    pub(crate) fn flush(&mut self, now: Instant, mut send: impl FnMut(&[u8])) {
        loop {
            let next_src = self.source_queue.front().filter(|p| p.due <= now);
            let next_rpr = self.repair_queue.front().filter(|p| p.due <= now);
            let take_src = match (next_src, next_rpr) {
                (Some(s), Some(r)) => s.due <= r.due,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            let pkt = if take_src {
                self.source_queue.pop_front()
            } else {
                self.repair_queue.pop_front()
            };
            if let Some(pkt) = pkt {
                send(&pkt.body);
                self.recycle(pkt.body);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fec_profile_scales_with_latency() {
        // Zero means Roc's default 200ms.
        assert_eq!(
            fec_profile(Duration::ZERO),
            fec_profile(Duration::from_millis(200))
        );
        assert_eq!(
            fec_profile(Duration::from_millis(200)).fec,
            Fec::Rs8m {
                source: 18,
                repair: 10
            }
        );
        assert_eq!(
            fec_profile(Duration::from_millis(150)).fec,
            Fec::Rs8m {
                source: 12,
                repair: 8
            }
        );
        assert_eq!(
            fec_profile(Duration::from_millis(100)).fec,
            Fec::Rs8m {
                source: 8,
                repair: 5
            }
        );
        assert_eq!(
            fec_profile(Duration::from_millis(60)).fec,
            Fec::Rs8m {
                source: 6,
                repair: 3
            }
        );
        let tiny = fec_profile(Duration::from_millis(40));
        assert_eq!(
            tiny.fec,
            Fec::Rs8m {
                source: 4,
                repair: 2
            }
        );
        assert_eq!(tiny.pacer.repair_step, Duration::ZERO);
    }

    #[test]
    fn paces_source_and_repair_bursts_while_sending_reports_immediately() {
        let profile = fec_profile(Duration::from_millis(200));
        let mut pacer = Pacer::new(profile.pacer);
        let t0 = Instant::now();
        let mut log: Vec<(u64, u8, u8)> = Vec::new();
        let entry =
            |at: Instant, body: &[u8]| (at.duration_since(t0).as_millis() as u64, body[0], body[1]);

        // Simulate a 4-source + 10-repair + 1-report burst at t0.
        for i in 0..4u8 {
            let body = [Channel::Source as u8, i];
            pacer.enqueue(&body, t0, &mut |b| log.push(entry(t0, b)));
        }
        for i in 0..10u8 {
            let body = [Channel::Repair as u8, i];
            pacer.enqueue(&body, t0, &mut |b| log.push(entry(t0, b)));
        }
        let report = [Channel::Report as u8, 99];
        pacer.enqueue(&report, t0, &mut |b| log.push(entry(t0, b)));

        // Packet 0 of source and the RTCP report went out immediately at t0.
        assert_eq!(
            log,
            vec![
                (0, Channel::Source as u8, 0),
                (0, Channel::Report as u8, 99),
            ]
        );
        assert!(pacer.has_pending());

        // Advance time 1ms at a time; verify smooth 5ms source spacing and
        // repairs starting 15ms after the last source packet (t=15ms -> t=30ms).
        for ms in 1..=90u64 {
            let now = t0 + Duration::from_millis(ms);
            pacer.flush(now, |b| log.push(entry(now, b)));
        }
        assert!(!pacer.has_pending());

        let sources: Vec<(u64, u8)> = log
            .iter()
            .filter(|&&(_, ch, _)| ch == Channel::Source as u8)
            .map(|&(ms, _, idx)| (ms, idx))
            .collect();
        assert_eq!(sources, vec![(0, 0), (5, 1), (10, 2), (15, 3)]);

        let repairs: Vec<(u64, u8)> = log
            .iter()
            .filter(|&&(_, ch, _)| ch == Channel::Repair as u8)
            .map(|&(ms, _, idx)| (ms, idx))
            .collect();
        assert_eq!(
            repairs,
            vec![
                (30, 0),
                (35, 1),
                (40, 2),
                (45, 3),
                (50, 4),
                (55, 5),
                (60, 6),
                (65, 7),
                (70, 8),
                (75, 9),
            ]
        );
    }

    #[test]
    fn queue_is_bounded_when_flushes_lag() {
        let profile = fec_profile(Duration::from_millis(200));
        let mut pacer = Pacer::new(profile.pacer);
        let t0 = Instant::now();
        let mut sent = 0usize;
        for i in 0..(MAX_QUEUED_PER_CHANNEL * 2) {
            let body = [Channel::Source as u8, i as u8];
            pacer.enqueue(&body, t0, &mut |_| sent += 1);
        }
        assert!(sent >= MAX_QUEUED_PER_CHANNEL);
        assert!(pacer.source_queue.len() <= MAX_QUEUED_PER_CHANNEL);
    }
}
