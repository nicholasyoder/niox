//! Audio diagnostic helpers: rate-limited drop counters and PipeWire
//! timeline discontinuity (xrun) detection.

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
        self.total += 1;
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
            self.suppressed += 1;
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
}
