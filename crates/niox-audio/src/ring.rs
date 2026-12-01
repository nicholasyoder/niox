//! Wait-free single-producer, single-consumer ringbuffer for interleaved
//! stereo `f32` audio frames.
//!
//! Uses `AtomicU32` sample storage (storing `f32::to_bits`) and
//! cache-line-padded wrapping frame counters (`head`, `tail`) so both the
//! PipeWire RT callback and the audio worker thread can move audio with zero
//! locks, zero heap allocations, zero syscalls, and zero `unsafe` code.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use crate::streams::Fader;

/// Stereo channels per frame.
const CHANNELS: usize = 2;

/// Bytes per interleaved stereo `f32` frame.
pub(crate) const FRAME_BYTES: usize = CHANNELS * size_of::<f32>();

/// Isolates producer and consumer cursors onto separate cache lines to avoid
/// false sharing between the PipeWire RT thread and the worker thread.
#[repr(align(64))]
#[derive(Debug)]
struct CachePadded<T>(T);

/// Lock-free SPSC ringbuffer holding interleaved stereo `f32` frames.
///
/// Capacity is always a power of two in frames; operations always advance in
/// whole stereo frames so L/R channels can never drift out of alignment.
pub(crate) struct StereoRing {
    buf: Box<[AtomicU32]>,
    cap_frames: usize,
    mask: usize,
    /// Next frame index to read (written only by the consumer).
    head: CachePadded<AtomicUsize>,
    /// Next frame index to write (written only by the producer).
    tail: CachePadded<AtomicUsize>,
}

impl std::fmt::Debug for StereoRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StereoRing")
            .field("cap_frames", &self.cap_frames)
            .field("len_frames", &self.len_frames())
            .finish_non_exhaustive()
    }
}

impl StereoRing {
    /// Creates a ringbuffer holding `cap_frames` stereo frames.
    ///
    /// `cap_frames` must be a non-zero power of two.
    pub(crate) fn new(cap_frames: usize) -> Self {
        debug_assert!(cap_frames.is_power_of_two());
        let samples = cap_frames * CHANNELS;
        let mut vec = Vec::with_capacity(samples);
        vec.resize_with(samples, || AtomicU32::new(0));
        Self {
            buf: vec.into_boxed_slice(),
            cap_frames,
            mask: cap_frames - 1,
            head: CachePadded(AtomicUsize::new(0)),
            tail: CachePadded(AtomicUsize::new(0)),
        }
    }

    /// Capacity in stereo frames.
    #[cfg(test)]
    pub(crate) fn capacity_frames(&self) -> usize {
        self.cap_frames
    }

    /// Approximate number of frames currently buffered. Safe to call from any
    /// thread (including the PipeWire main loop when reporting playback delay).
    pub(crate) fn len_frames(&self) -> usize {
        // Read `head` before `tail` so `tail.wrapping_sub(head)` never
        // underflows even when producer and consumer advance concurrently.
        let head = self.head.0.load(Ordering::Acquire);
        let tail = self.tail.0.load(Ordering::Acquire);
        tail.wrapping_sub(head).min(self.cap_frames)
    }

    /// Number of free stereo frames available to push (exact on the producer
    /// thread).
    pub(crate) fn free_frames(&self) -> usize {
        let tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        self.cap_frames.saturating_sub(tail.wrapping_sub(head))
    }

    /// Producer (RT capture): pushes as many whole stereo frames from
    /// little-endian `f32` `bytes` as fit, returning the number of frames
    /// written. Never blocks or allocates.
    pub(crate) fn push_le_bytes(&self, bytes: &[u8]) -> usize {
        let frames = bytes.len() / FRAME_BYTES;
        if frames == 0 {
            return 0;
        }
        let tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        let free = self.cap_frames - tail.wrapping_sub(head);
        let count = frames.min(free);
        if count == 0 {
            return 0;
        }
        let chunks = bytes[..count * FRAME_BYTES].as_chunks::<4>().0;
        for f in 0..count {
            let slot = ((tail.wrapping_add(f)) & self.mask) * CHANNELS;
            self.buf[slot].store(u32::from_le_bytes(chunks[f * 2]), Ordering::Relaxed);
            self.buf[slot + 1].store(u32::from_le_bytes(chunks[f * 2 + 1]), Ordering::Relaxed);
        }
        self.tail
            .0
            .store(tail.wrapping_add(count), Ordering::Release);
        count
    }

    /// Producer (worker playback): pushes as many whole stereo frames from
    /// interleaved `samples` as fit, returning the number of frames written.
    pub(crate) fn push_f32(&self, samples: &[f32]) -> usize {
        let frames = samples.len() / CHANNELS;
        if frames == 0 {
            return 0;
        }
        let tail = self.tail.0.load(Ordering::Relaxed);
        let head = self.head.0.load(Ordering::Acquire);
        let free = self.cap_frames - tail.wrapping_sub(head);
        let count = frames.min(free);
        if count == 0 {
            return 0;
        }
        for f in 0..count {
            let slot = ((tail.wrapping_add(f)) & self.mask) * CHANNELS;
            self.buf[slot].store(samples[f * 2].to_bits(), Ordering::Relaxed);
            self.buf[slot + 1].store(samples[f * 2 + 1].to_bits(), Ordering::Relaxed);
        }
        self.tail
            .0
            .store(tail.wrapping_add(count), Ordering::Release);
        count
    }

    /// Consumer (worker capture): pops up to `out.len() / 2` stereo frames into
    /// `out`, returning the number of frames read.
    pub(crate) fn pop_f32(&self, out: &mut [f32]) -> usize {
        let max_frames = out.len() / CHANNELS;
        if max_frames == 0 {
            return 0;
        }
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let count = max_frames.min(avail);
        if count == 0 {
            return 0;
        }
        for f in 0..count {
            let slot = ((head.wrapping_add(f)) & self.mask) * CHANNELS;
            out[f * 2] = f32::from_bits(self.buf[slot].load(Ordering::Relaxed));
            out[f * 2 + 1] = f32::from_bits(self.buf[slot + 1].load(Ordering::Relaxed));
        }
        self.head
            .0
            .store(head.wrapping_add(count), Ordering::Release);
        count
    }

    /// Consumer (RT playback): pops up to `frames` stereo frames into
    /// little-endian `f32` `bytes`, applying `fader` toward `target_gain` on
    /// every frame and zero-filling any underrun tail while continuing to step
    /// `fader`. Returns the number of frames actually popped from the ring
    /// (`< frames` signals an underrun). Never blocks or allocates.
    pub(crate) fn pop_to_le_bytes_with_fader(
        &self,
        bytes: &mut [u8],
        frames: usize,
        fader: &mut Fader,
        target_gain: f32,
    ) -> usize {
        let frames = frames.min(bytes.len() / FRAME_BYTES);
        if frames == 0 {
            return 0;
        }
        let head = self.head.0.load(Ordering::Relaxed);
        let tail = self.tail.0.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let count = frames.min(avail);
        let out_chunks = bytes[..frames * FRAME_BYTES].as_chunks_mut::<4>().0;
        for f in 0..count {
            let slot = ((head.wrapping_add(f)) & self.mask) * CHANNELS;
            let l = f32::from_bits(self.buf[slot].load(Ordering::Relaxed));
            let r = f32::from_bits(self.buf[slot + 1].load(Ordering::Relaxed));
            let gain = fader.next_frame(target_gain);
            let (l, r) = if gain == 1.0 {
                (l, r)
            } else {
                (l * gain, r * gain)
            };
            out_chunks[f * 2] = l.to_le_bytes();
            out_chunks[f * 2 + 1] = r.to_le_bytes();
        }
        if count > 0 {
            self.head
                .0
                .store(head.wrapping_add(count), Ordering::Release);
        }
        let zero = 0.0f32.to_le_bytes();
        for f in count..frames {
            let _ = fader.next_frame(target_gain);
            out_chunks[f * 2] = zero;
            out_chunks[f * 2 + 1] = zero;
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    #[test]
    fn push_pop_wraparound_and_overrun() {
        let ring = StereoRing::new(4);
        assert_eq!(ring.capacity_frames(), 4);
        assert_eq!(ring.len_frames(), 0);
        assert_eq!(ring.free_frames(), 4);

        // Push 3 frames, verify counts.
        assert_eq!(ring.push_f32(&[1.0, -1.0, 2.0, -2.0, 3.0, -3.0]), 3);
        assert_eq!(ring.len_frames(), 3);
        assert_eq!(ring.free_frames(), 1);

        // Pushing 2 more only fits 1 (overrun).
        assert_eq!(ring.push_f32(&[4.0, -4.0, 5.0, -5.0]), 1);
        assert_eq!(ring.len_frames(), 4);
        assert_eq!(ring.free_frames(), 0);

        // Pop 2 frames, then push 2 frames across wraparound boundary.
        let mut out = [0.0f32; 4];
        assert_eq!(ring.pop_f32(&mut out), 2);
        assert_eq!(out, [1.0, -1.0, 2.0, -2.0]);
        assert_eq!(ring.push_f32(&[6.0, -6.0, 7.0, -7.0]), 2);

        let mut rest = [0.0f32; 10];
        assert_eq!(ring.pop_f32(&mut rest), 4);
        assert_eq!(&rest[..8], &[3.0, -3.0, 4.0, -4.0, 6.0, -6.0, 7.0, -7.0]);
        assert_eq!(ring.len_frames(), 0);
    }

    #[test]
    fn le_bytes_round_trip_and_underrun_fills_silence() {
        let ring = StereoRing::new(8);
        let samples = [0.25f32, -0.5, 0.75, -1.0];
        let mut in_bytes = Vec::new();
        for s in samples {
            in_bytes.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(ring.push_le_bytes(&in_bytes), 2);

        let mut out_bytes = vec![0xffu8; 4 * FRAME_BYTES];
        let mut fader = Fader::new(1.0);
        let popped = ring.pop_to_le_bytes_with_fader(&mut out_bytes, 4, &mut fader, 1.0);
        assert_eq!(popped, 2);

        let got: Vec<f32> = out_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        assert_eq!(got, vec![0.25, -0.5, 0.75, -1.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn concurrent_spsc_preserves_order() {
        let ring = Arc::new(StereoRing::new(256));
        let total_frames = 100_000usize;
        let producer = {
            let ring = Arc::clone(&ring);
            thread::spawn(move || {
                let mut sent = 0usize;
                let mut chunk = vec![0.0f32; 64 * CHANNELS];
                while sent < total_frames {
                    let n = (total_frames - sent).min(64);
                    for i in 0..n {
                        let v = (sent + i) as f32;
                        chunk[i * 2] = v;
                        chunk[i * 2 + 1] = -v;
                    }
                    let mut off = 0;
                    while off < n {
                        let pushed = ring.push_f32(&chunk[off * 2..n * 2]);
                        off += pushed;
                        if pushed == 0 {
                            thread::yield_now();
                        }
                    }
                    sent += n;
                }
            })
        };

        let mut received = 0usize;
        let mut buf = vec![0.0f32; 37 * CHANNELS];
        while received < total_frames {
            let popped = ring.pop_f32(&mut buf);
            if popped == 0 {
                thread::yield_now();
                continue;
            }
            for i in 0..popped {
                let expected = (received + i) as f32;
                assert_eq!(buf[i * 2], expected);
                assert_eq!(buf[i * 2 + 1], -expected);
            }
            received += popped;
        }
        producer.join().unwrap();
        assert_eq!(ring.len_frames(), 0);
    }
}
