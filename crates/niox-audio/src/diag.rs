//! Audio diagnostic helpers: rate-limited drop counters and PipeWire
//! timeline discontinuity (xrun) detection.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::FORMAT;

/// Minimum interval between repeated warnings for the same diagnostic
/// condition.
pub(crate) const WARN_INTERVAL: Duration = Duration::from_secs(5);

/// Minimum extra gap above a quantum before a PipeWire tick jump counts as
/// an xrun (avoids false positives on small resampler/clock jitter).
const MIN_XRUN_MARGIN: Duration = Duration::from_millis(5);

/// Information returned when a rate-limited warning is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DropReport {
    pub(crate) total: u64,
    pub(crate) suppressed: u64,
}

/// Counts occurrences of a drop or xrun condition and emits a warning
/// immediately on the first occurrence, then at most once per
/// [`WARN_INTERVAL`].
#[derive(Debug, Default)]
pub(crate) struct RateLimit {
    total: u64,
    suppressed: u64,
    last_warn: Option<Instant>,
}

impl RateLimit {
    pub(crate) fn record(&mut self, now: Instant) -> Option<DropReport> {
        self.record_many(1, now)
    }

    /// Records `count` occurrences (or flushes pending suppressed events when
    /// `count == 0`), emitting at most once per [`WARN_INTERVAL`].
    pub(crate) fn record_many(&mut self, count: u64, now: Instant) -> Option<DropReport> {
        if count == 0 {
            return self.flush(now);
        }
        self.total += count;
        let due = self
            .last_warn
            .is_none_or(|last| now.saturating_duration_since(last) >= WARN_INTERVAL);
        if due {
            let suppressed = std::mem::take(&mut self.suppressed) + (count - 1);
            self.last_warn = Some(now);
            Some(DropReport {
                total: self.total,
                suppressed,
            })
        } else {
            self.suppressed += count;
            None
        }
    }

    /// Reports suppressed events once [`WARN_INTERVAL`] has passed since the
    /// last warning, so a short burst's full size is still surfaced after it
    /// ends.
    pub(crate) fn flush(&mut self, now: Instant) -> Option<DropReport> {
        if self.suppressed == 0 {
            return None;
        }
        let due = self
            .last_warn
            .is_none_or(|last| now.saturating_duration_since(last) >= WARN_INTERVAL);
        if due {
            let suppressed = std::mem::take(&mut self.suppressed);
            self.last_warn = Some(now);
            Some(DropReport {
                total: self.total,
                suppressed,
            })
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn total(&self) -> u64 {
        self.total
    }
}

/// Audio duration of `frames` at [`FORMAT.rate`].
pub(crate) fn frame_duration(frames: usize) -> Duration {
    let ns = (frames as u128).saturating_mul(1_000_000_000) / u128::from(FORMAT.rate);
    Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
}

/// Tracks PipeWire's `pw_time.ticks` between consecutive `process()` calls
/// on a streaming node to detect missed graph cycles (xruns).
#[derive(Debug, Default)]
pub(crate) struct TimelineMonitor {
    prev: Option<(u64, (u32, u32), usize)>,
}

impl TimelineMonitor {
    pub(crate) fn reset(&mut self) {
        self.prev = None;
    }

    /// Checks a new `process()` sample `(ticks, rate_num, rate_denom, frames)`.
    /// Returns the estimated missed duration if the graph timeline jumped
    /// significantly beyond one quantum (and, when `max_gap` is set, stayed
    /// within it so ordinary capture pauses aren't flagged as xruns).
    pub(crate) fn check(
        &mut self,
        ticks: u64,
        rate_num: u32,
        rate_denom: u32,
        frames: usize,
        max_gap: Option<Duration>,
    ) -> Option<Duration> {
        if ticks == 0 || rate_num == 0 || rate_denom == 0 || frames == 0 {
            return None;
        }
        let rate = (rate_num, rate_denom);
        let prev = self.prev.replace((ticks, rate, frames))?;
        let (prev_ticks, prev_rate, prev_frames) = prev;
        if prev_rate != rate || ticks <= prev_ticks {
            return None;
        }
        let delta_ticks = u128::from(ticks - prev_ticks);
        let delta_ns = delta_ticks
            .saturating_mul(1_000_000_000)
            .saturating_mul(u128::from(rate_num))
            / u128::from(rate_denom);
        // Use the larger of the previous and current buffer durations so a
        // quantum change in either direction never looks like a missed cycle.
        let expected_ns = u128::try_from(prev_frames.max(frames))
            .unwrap_or(u128::MAX)
            .saturating_mul(1_000_000_000)
            / u128::from(FORMAT.rate);
        let margin_ns = (expected_ns / 2).max(MIN_XRUN_MARGIN.as_nanos());
        if delta_ns <= expected_ns.saturating_add(margin_ns) {
            return None;
        }
        let missed =
            Duration::from_nanos(u64::try_from(delta_ns - expected_ns).unwrap_or(u64::MAX));
        if max_gap.is_some_and(|max| missed > max) {
            return None;
        }
        Some(missed)
    }
}

/// Lock-free diagnostic counters updated on PipeWire's RT thread and drained
/// on the main loop thread so RT `process()` never formats strings, allocates,
/// or takes `tracing` locks.
#[derive(Debug, Default)]
pub(crate) struct RtDiag {
    no_buffer: AtomicU64,
    corrupted: AtomicU64,
    xruns: AtomicU64,
    last_missed_ms: AtomicU64,
    slow_process: AtomicU64,
    last_elapsed_ms: AtomicU64,
    last_budget_ms: AtomicU64,
    ring_xruns: AtomicU64,
}

/// Counts drained from [`RtDiag`] since the previous poll.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RtDiagSnapshot {
    pub(crate) no_buffer: u64,
    pub(crate) corrupted: u64,
    pub(crate) xruns: u64,
    pub(crate) last_missed_ms: u64,
    pub(crate) slow_process: u64,
    pub(crate) last_elapsed_ms: u64,
    pub(crate) last_budget_ms: u64,
    pub(crate) ring_xruns: u64,
}

impl RtDiag {
    pub(crate) fn record_no_buffer(&self) {
        self.no_buffer.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_corrupted(&self) {
        self.corrupted.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_xrun(&self, missed: Duration) {
        let ms = u64::try_from(missed.as_millis()).unwrap_or(u64::MAX);
        self.last_missed_ms.store(ms, Ordering::Relaxed);
        self.xruns.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_slow_process(&self, elapsed: Duration, budget: Duration) {
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        self.last_elapsed_ms.store(elapsed_ms, Ordering::Relaxed);
        self.last_budget_ms.store(budget_ms, Ordering::Relaxed);
        self.slow_process.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_ring_xrun(&self) {
        self.ring_xruns.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn take(&self) -> RtDiagSnapshot {
        RtDiagSnapshot {
            no_buffer: self.no_buffer.swap(0, Ordering::Relaxed),
            corrupted: self.corrupted.swap(0, Ordering::Relaxed),
            xruns: self.xruns.swap(0, Ordering::Relaxed),
            last_missed_ms: self.last_missed_ms.load(Ordering::Relaxed),
            slow_process: self.slow_process.swap(0, Ordering::Relaxed),
            last_elapsed_ms: self.last_elapsed_ms.load(Ordering::Relaxed),
            last_budget_ms: self.last_budget_ms.load(Ordering::Relaxed),
            ring_xruns: self.ring_xruns.swap(0, Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_reports_immediately_suppresses_and_flushes() {
        let mut limit = RateLimit::default();
        let t0 = Instant::now();

        assert_eq!(
            limit.record(t0),
            Some(DropReport {
                total: 1,
                suppressed: 0
            })
        );
        assert_eq!(limit.record(t0 + Duration::from_millis(10)), None);
        assert_eq!(limit.record(t0 + Duration::from_millis(20)), None);
        assert_eq!(limit.flush(t0 + Duration::from_secs(4)), None);
        assert_eq!(
            limit.flush(t0 + WARN_INTERVAL),
            Some(DropReport {
                total: 3,
                suppressed: 2
            })
        );
        // Nothing new suppressed: flush stays quiet.
        assert_eq!(limit.flush(t0 + WARN_INTERVAL * 2), None);
        assert_eq!(limit.total(), 3);
    }

    #[test]
    fn timeline_monitor_detects_xruns_without_false_positives() {
        let mut mon = TimelineMonitor::default();
        let mut ticks = 48_000u64;

        // Steady 1024-frame cycles (21.3ms): clean.
        for _ in 0..10 {
            assert_eq!(mon.check(ticks, 1, 48_000, 1024, None), None);
            ticks += 1024;
        }

        // Quantum change down (1024 -> 512) and back up (512 -> 1024): clean.
        assert_eq!(mon.check(ticks, 1, 48_000, 512, None), None);
        ticks += 512;
        assert_eq!(mon.check(ticks, 1, 48_000, 512, None), None);
        ticks += 512;
        assert_eq!(mon.check(ticks, 1, 48_000, 1024, None), None);
        ticks += 1024;
        assert_eq!(mon.check(ticks, 1, 48_000, 1024, None), None);

        // Missed one 1024-frame cycle (2048 ticks elapsed): xrun!
        ticks += 2048;
        let missed = mon.check(ticks, 1, 48_000, 1024, None).unwrap();
        assert!(
            missed.abs_diff(Duration::from_micros(21_333)) < Duration::from_millis(1),
            "{missed:?}"
        );

        // Next normal cycle is clean again.
        ticks += 1024;
        assert_eq!(mon.check(ticks, 1, 48_000, 1024, None), None);

        // Reset (e.g. stream paused) suppresses the following jump.
        mon.reset();
        ticks += 48_000;
        assert_eq!(mon.check(ticks, 1, 48_000, 1024, None), None);

        // On a capture sink with max_gap = 100ms, a 200ms pause isn't an xrun,
        // while a 42ms mid-playback stall is.
        let cap = Some(Duration::from_millis(100));
        ticks += 1024 + 9_600; // +200ms pause
        assert_eq!(mon.check(ticks, 1, 48_000, 1024, cap), None);
        ticks += 1024 + 2048; // +42.7ms missed
        assert!(mon.check(ticks, 1, 48_000, 1024, cap).is_some());
    }

    #[test]
    fn rt_diag_accumulates_and_drains_counts() {
        let diag = RtDiag::default();
        diag.record_no_buffer();
        diag.record_corrupted();
        diag.record_xrun(Duration::from_millis(21));
        diag.record_xrun(Duration::from_millis(42));
        diag.record_slow_process(Duration::from_millis(25), Duration::from_millis(21));
        diag.record_ring_xrun();

        let snap = diag.take();
        assert_eq!(
            snap,
            RtDiagSnapshot {
                no_buffer: 1,
                corrupted: 1,
                xruns: 2,
                last_missed_ms: 42,
                slow_process: 1,
                last_elapsed_ms: 25,
                last_budget_ms: 21,
                ring_xruns: 1,
            }
        );

        let empty = diag.take();
        assert_eq!(empty.no_buffer, 0);
        assert_eq!(empty.xruns, 0);
        assert_eq!(empty.ring_xruns, 0);
    }

    #[test]
    fn rate_limit_record_many_batches_and_flushes() {
        let mut limit = RateLimit::default();
        let t0 = Instant::now();
        assert_eq!(
            limit.record_many(3, t0),
            Some(DropReport {
                total: 3,
                suppressed: 2
            })
        );
        assert_eq!(limit.record_many(2, t0 + Duration::from_secs(1)), None);
        assert_eq!(limit.record_many(0, t0 + Duration::from_secs(2)), None);
        assert_eq!(
            limit.record_many(0, t0 + WARN_INTERVAL),
            Some(DropReport {
                total: 5,
                suppressed: 2
            })
        );
        assert_eq!(limit.record_many(0, t0 + WARN_INTERVAL * 2), None);
    }
}
