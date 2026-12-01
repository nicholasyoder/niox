//! Forwarding libroc's log messages to `tracing`, promoting glitch and drop
//! events to rate-limited warnings.
//!
//! libroc 0.4 emits late-packet drops, unrecovered FEC losses, latency-tuner
//! excursions, and watchdog blank/timeout events at `ROC_LOG_DEBUG` (and
//! future versions may emit them at `ROC_LOG_NOTE`). When `tracing` allows
//! `WARN`, libroc's level is raised to `ROC_LOG_DEBUG` so those events reach
//! the handler; routine debug messages are still logged at `tracing::debug!`
//! and discarded cheaply under default `info` filtering.

use std::ffi::{CStr, c_void};
use std::ptr;
use std::sync::{Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use crate::sys;

/// Minimum interval between repeated warnings for the same Roc event kind.
const WARN_INTERVAL: Duration = Duration::from_secs(5);

/// Categories of Roc audio-glitch events surfaced at `warn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RocEvent {
    LatePacket = 0,
    FecLoss = 1,
    LatencyTuner = 2,
    Watchdog = 3,
}

impl RocEvent {
    const COUNT: usize = 4;

    fn as_str(self) -> &'static str {
        match self {
            Self::LatePacket => "late_packet",
            Self::FecLoss => "fec_loss",
            Self::LatencyTuner => "latency_tuner",
            Self::Watchdog => "watchdog",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Report {
    total: u64,
    suppressed: u64,
}

#[derive(Debug)]
struct RateLimit {
    total: u64,
    suppressed: u64,
    last_warn: Option<Instant>,
}

impl RateLimit {
    const fn new() -> Self {
        Self {
            total: 0,
            suppressed: 0,
            last_warn: None,
        }
    }

    fn record(&mut self, now: Instant, interval: Duration) -> Option<Report> {
        self.total += 1;
        let due = self
            .last_warn
            .is_none_or(|last| now.saturating_duration_since(last) >= interval);
        if due {
            let suppressed = std::mem::take(&mut self.suppressed);
            self.last_warn = Some(now);
            Some(Report {
                total: self.total,
                suppressed,
            })
        } else {
            self.suppressed += 1;
            None
        }
    }
}

#[derive(Debug)]
struct Limiter {
    buckets: [RateLimit; RocEvent::COUNT],
}

impl Limiter {
    const fn new() -> Self {
        Self {
            buckets: [
                RateLimit::new(),
                RateLimit::new(),
                RateLimit::new(),
                RateLimit::new(),
            ],
        }
    }

    fn record(&mut self, event: RocEvent, now: Instant) -> Option<Report> {
        self.buckets[event as usize].record(now, WARN_INTERVAL)
    }
}

static LIMITER: Mutex<Limiter> = Mutex::new(Limiter::new());

/// Classifies a `ROC_LOG_NOTE` or `ROC_LOG_DEBUG` message body as a
/// noteworthy glitch/drop event, or `None` for routine debug chatter.
fn classify(body: &str) -> Option<RocEvent> {
    if body.starts_with("depacketizer: dropping late packet")
        || (body.starts_with("fec reader: dropping ") && !body.contains("decoding not started"))
    {
        return Some(RocEvent::LatePacket);
    }

    if unrecovered_fec(body)
        || (body.starts_with("fec reader: source queue:") && nonzero_u64_field(body, "dropped="))
        || body.starts_with("fec reader: too long source block number jump")
        || body.starts_with("fec reader: can't parse repaired packet")
        || (body.starts_with("depacketizer: fetched=") && nonzero_u64_field(body, "dropped="))
        || (body.starts_with("depacketizer: ts=") && nonzero_f64_field(body, "loss_ratio="))
        || body.starts_with("sorted queue: queue is full, dropping packet")
        || body.starts_with("router: can't route packet, dropping")
    {
        return Some(RocEvent::FecLoss);
    }

    if body.starts_with("latency tuner: latency out of bounds")
        || body.starts_with("latency monitor: scaling factor out of bounds")
        || body.starts_with("feedback monitor: scaling factor out of bounds")
        || body.starts_with("feedback monitor: no reports from receiver during timeout")
    {
        return Some(RocEvent::LatencyTuner);
    }

    if body.starts_with("watchdog: choppy_playback timeout reached")
        || body.starts_with("watchdog: no_playback timeout reached")
        || body
            .strip_prefix("watchdog: status: ")
            .is_some_and(|s| !s.contains('w') && (s.contains('b') || s.contains('i')))
    {
        return Some(RocEvent::Watchdog);
    }

    None
}

/// True for `openfec decoder: repaired X/Y/Z <source_map> <repair_map>` when
/// at least one lost source packet could not be recovered (`X` in the source
/// bitmap). A lost repair packet (`x` in the second bitmap) lowers `X/Y` even
/// when every source packet was recovered, so the source bitmap is checked
/// when present.
fn unrecovered_fec(body: &str) -> bool {
    let Some(rest) = body.strip_prefix("openfec decoder: repaired ") else {
        return false;
    };
    let mut tokens = rest.split_whitespace();
    let Some(counts) = tokens.next() else {
        return false;
    };
    if let Some(source_map) = tokens.next() {
        return source_map.contains('X');
    }
    let mut parts = counts.split('/');
    let (Some(repaired), Some(lost)) = (parts.next(), parts.next()) else {
        return false;
    };
    match (repaired.parse::<u32>(), lost.parse::<u32>()) {
        (Ok(repaired), Ok(lost)) => repaired < lost,
        _ => false,
    }
}

fn nonzero_u64_field(body: &str, key: &str) -> bool {
    let Some((_, rest)) = body.split_once(key) else {
        return false;
    };
    let value = rest.split_whitespace().next().unwrap_or("");
    value.parse::<u64>().is_ok_and(|n| n > 0)
}

fn nonzero_f64_field(body: &str, key: &str) -> bool {
    let Some((_, rest)) = body.split_once(key) else {
        return false;
    };
    let value = rest.split_whitespace().next().unwrap_or("");
    value.parse::<f64>().is_ok_and(|n| n > 0.0)
}

/// Routes libroc's log to `tracing` (once per process), at a level high
/// enough for glitch/drop diagnostics to surface as warnings.
pub(crate) fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let level = roc_level(tracing::level_filters::LevelFilter::current());
        // SAFETY: log_handler matches roc_log_handler and is valid for the
        // life of the process; it ignores the (null) argument.
        unsafe {
            sys::roc_log_set_level(level);
            sys::roc_log_set_handler(Some(log_handler), ptr::null_mut());
        }
    });
}

fn roc_level(filter: tracing::level_filters::LevelFilter) -> sys::roc_log_level {
    use tracing::level_filters::LevelFilter;
    match filter {
        LevelFilter::TRACE => sys::ROC_LOG_TRACE,
        LevelFilter::DEBUG | LevelFilter::INFO | LevelFilter::WARN => sys::ROC_LOG_DEBUG,
        LevelFilter::ERROR => sys::ROC_LOG_ERROR,
        LevelFilter::OFF => sys::ROC_LOG_NONE,
    }
}

unsafe extern "C" fn log_handler(message: *const sys::roc_log_message, _arg: *mut c_void) {
    // SAFETY: libroc passes a valid message for the duration of the call.
    let Some(message) = (unsafe { message.as_ref() }) else {
        return;
    };
    let text = |s: *const std::ffi::c_char| {
        if s.is_null() {
            std::borrow::Cow::Borrowed("")
        } else {
            // SAFETY: libroc's strings are NUL-terminated and live for the
            // call.
            unsafe { CStr::from_ptr(s) }.to_string_lossy()
        }
    };
    let module = text(message.module);
    let body = text(message.text);
    match message.level {
        sys::ROC_LOG_ERROR => tracing::error!(target: "roc", %module, "{body}"),
        sys::ROC_LOG_INFO => tracing::info!(target: "roc", %module, "{body}"),
        sys::ROC_LOG_NOTE | sys::ROC_LOG_DEBUG => {
            if let Some(event) = classify(&body) {
                let report = LIMITER
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .record(event, Instant::now());
                if let Some(Report { total, suppressed }) = report {
                    if suppressed > 0 {
                        tracing::warn!(
                            target: "roc",
                            %module,
                            event = event.as_str(),
                            count = total,
                            suppressed,
                            "{body} (count={total}, suppressed={suppressed})"
                        );
                    } else {
                        tracing::warn!(
                            target: "roc",
                            %module,
                            event = event.as_str(),
                            count = total,
                            "{body} (count={total})"
                        );
                    }
                    return;
                }
            }
            tracing::debug!(target: "roc", %module, "{body}");
        }
        _ => tracing::trace!(target: "roc", %module, "{body}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roc_level_enables_debug_when_warnings_are_enabled() {
        use tracing::level_filters::LevelFilter;
        assert_eq!(roc_level(LevelFilter::OFF), sys::ROC_LOG_NONE);
        assert_eq!(roc_level(LevelFilter::ERROR), sys::ROC_LOG_ERROR);
        assert_eq!(roc_level(LevelFilter::WARN), sys::ROC_LOG_DEBUG);
        assert_eq!(roc_level(LevelFilter::INFO), sys::ROC_LOG_DEBUG);
        assert_eq!(roc_level(LevelFilter::DEBUG), sys::ROC_LOG_DEBUG);
        assert_eq!(roc_level(LevelFilter::TRACE), sys::ROC_LOG_TRACE);
    }

    #[test]
    fn classifies_glitch_events_without_false_positives() {
        // Late packets.
        assert_eq!(
            classify("depacketizer: dropping late packet: ts=241194198 pkt_ts=241180496"),
            Some(RocEvent::LatePacket)
        );
        assert_eq!(
            classify(
                "fec reader: dropping source packet from previous block: cur_sbn=10 pkt_sbn=9 pkt_esi=1"
            ),
            Some(RocEvent::LatePacket)
        );
        // Normal startup skip before block alignment is not a glitch.
        assert_eq!(
            classify(
                "fec reader: dropping repair packet from previous blocks, decoding not started: cur_sbn=10 pkt_sbn=9"
            ),
            None
        );

        // Unrecovered FEC loss vs. cleanly repaired loss (including lost repair packets).
        assert_eq!(
            classify("openfec decoder: repaired 0/15/255 .XXXXXXXXXXXXXXX.. ........."),
            Some(RocEvent::FecLoss)
        );
        assert_eq!(
            classify("openfec decoder: repaired 1/3/255 .rX............... ...x....."),
            Some(RocEvent::FecLoss)
        );
        assert_eq!(
            classify("openfec decoder: repaired 2/2/255 .r.........r...... ........."),
            None
        );
        assert_eq!(
            classify("openfec decoder: repaired 1/2/255 ..............r... ...x....."),
            None
        );

        // Depacketizer / FEC queue / router loss.
        assert_eq!(classify("depacketizer: ts=40 loss_ratio=0.00000"), None);
        assert_eq!(
            classify("depacketizer: ts=40 loss_ratio=0.05000"),
            Some(RocEvent::FecLoss)
        );
        assert_eq!(
            classify("fec reader: source queue: fetched=18 added=18 dropped=0"),
            None
        );
        assert_eq!(
            classify("fec reader: source queue: fetched=18 added=18 dropped=3"),
            Some(RocEvent::FecLoss)
        );
        // Startup repair queue flush before first block is ignored.
        assert_eq!(classify("fec reader: repair queue: dropped=10"), None);
        assert_eq!(
            classify("sorted queue: queue is full, dropping packet: max_size=200"),
            Some(RocEvent::FecLoss)
        );

        // Latency tuner.
        assert_eq!(
            classify(
                "latency tuner: latency out of bounds: latency=-47(-0.979ms) target=9600(200.000ms) min=0(0.000ms) max=19200(400.000ms) stale=0(0.000ms)"
            ),
            Some(RocEvent::LatencyTuner)
        );
        assert_eq!(
            classify(
                "latency tuner: e2e_latency=0(0.000ms) niq_latency=9226(192.208ms) target_latency=9600(200.000ms)"
            ),
            None
        );
        assert_eq!(
            classify("latency monitor: scaling factor out of bounds: scaling=1.050000"),
            Some(RocEvent::LatencyTuner)
        );

        // Watchdog: warmup status bars are routine, post-warmup blanks/incompletes warn.
        assert_eq!(classify("watchdog: status: wwwwwwwwwwwwwwwwwwww"), None);
        assert_eq!(classify("watchdog: status: wb.................."), None);
        assert_eq!(classify("watchdog: status: ...................."), None);
        assert_eq!(
            classify("watchdog: status: ..ibbbbbbbbbbbbbbbbb"),
            Some(RocEvent::Watchdog)
        );
        assert_eq!(
            classify("watchdog: status: bbbbbbbbbbbbbbbbbbbb"),
            Some(RocEvent::Watchdog)
        );
        assert_eq!(
            classify(
                "watchdog: choppy_playback timeout reached: every window had frames with packet drops"
            ),
            Some(RocEvent::Watchdog)
        );
        assert_eq!(
            classify("watchdog: no_playback timeout reached: every frame was blank during timeout"),
            Some(RocEvent::Watchdog)
        );
    }

    #[test]
    fn rate_limits_per_event_category() {
        let mut limiter = Limiter::new();
        let t0 = Instant::now();

        // First event warns immediately.
        assert_eq!(
            limiter.record(RocEvent::FecLoss, t0),
            Some(Report {
                total: 1,
                suppressed: 0
            })
        );
        // Another event of a different category is independent.
        assert_eq!(
            limiter.record(RocEvent::Watchdog, t0),
            Some(Report {
                total: 1,
                suppressed: 0
            })
        );
        // Repeated events within the interval are suppressed and counted.
        for i in 1..=4 {
            assert_eq!(
                limiter.record(RocEvent::FecLoss, t0 + Duration::from_secs(i)),
                None
            );
        }
        // First event at or after the interval warns with the suppressed count.
        assert_eq!(
            limiter.record(RocEvent::FecLoss, t0 + WARN_INTERVAL),
            Some(Report {
                total: 6,
                suppressed: 4
            })
        );
        // After a quiet gap, the next single glitch warns immediately with suppressed = 0.
        assert_eq!(
            limiter.record(RocEvent::FecLoss, t0 + WARN_INTERVAL * 3),
            Some(Report {
                total: 7,
                suppressed: 0
            })
        );
    }
}
