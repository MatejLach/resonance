//! Lock-free, single-producer single-consumer (SPSC) raw byte ring buffer for real-time
//! hardware audio callbacks (e.g., macOS CoreAudio HAL `AudioDeviceIOProc`).
//!
//! Guarantees:
//! - **Bit-exact**: Copies raw integer PCM bytes verbatim with zero conversion or scaling.
//! - **Wait-free real-time consumer**: Zero heap allocations, zero locks, zero syscalls inside
//!   the audio hardware callback (`pop_or_silence`).
//! - **Safe wrap-around**: Power-of-two capacity with `Acquire`/`Release` atomic head/tail indices.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Wait-free SPSC frame-aligned raw PCM ring buffer.
///
/// The producer (decode thread) calls [`Self::push_slice`] and [`Self::request_flush`];
/// the real-time consumer (OS audio hardware callback) calls [`Self::pop_or_silence`].
/// Capacity, writes, and reads are strictly aligned to `frame_bytes` so multi-byte
/// samples such as 24-bit packed `S24_3LE` (6 bytes per stereo frame) can never
/// split across a ring wraparound or buffer underrun.
pub struct PcmRingBuffer {
    buf: Box<[UnsafeCell<u8>]>,
    frame_bytes: usize,
    cap_frames: usize,
    frame_mask: usize,
    /// Monotonically wrapping frame write index (owned by producer).
    write_frames: AtomicUsize,
    /// Monotonically wrapping frame read index (owned by consumer).
    read_frames: AtomicUsize,
    /// Set by producer on `drop_immediately()` so the RT callback flushes cleanly without races.
    flush_requested: AtomicBool,
}

// SAFETY: `PcmRingBuffer` enforces strict single-producer / single-consumer discipline:
// - Only the producer writes to `[write_frames .. read_frames + cap_frames)` and updates `write_frames` with `Release`.
// - Only the consumer reads from `[read_frames .. write_frames)` and updates `read_frames` with `Release`.
// - Disjoint index ranges are synchronized via `Acquire`/`Release` loads/stores.
unsafe impl Sync for PcmRingBuffer {}
unsafe impl Send for PcmRingBuffer {}

impl PcmRingBuffer {
    /// Allocate a frame-aligned ring buffer holding at least `min_bytes` of PCM data.
    /// Frame capacity is rounded up to a power of two so wraparound always lands on an
    /// exact frame boundary.
    pub fn with_capacity_at_least(min_bytes: usize, frame_bytes: usize) -> Self {
        let frame_bytes = frame_bytes.max(1);
        let min_frames = min_bytes.max(4096).div_ceil(frame_bytes).max(64);
        let cap_frames = min_frames.next_power_of_two();
        let cap_bytes = cap_frames * frame_bytes;
        let mut v = Vec::with_capacity(cap_bytes);
        for _ in 0..cap_bytes {
            v.push(UnsafeCell::new(0u8));
        }
        Self {
            buf: v.into_boxed_slice(),
            frame_bytes,
            cap_frames,
            frame_mask: cap_frames - 1,
            write_frames: AtomicUsize::new(0),
            read_frames: AtomicUsize::new(0),
            flush_requested: AtomicBool::new(false),
        }
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// Number of unread PCM bytes currently buffered (always a multiple of `frame_bytes`).
    pub fn available_read(&self) -> usize {
        let w = self.write_frames.load(Ordering::Acquire);
        let r = self.read_frames.load(Ordering::Acquire);
        w.wrapping_sub(r) * self.frame_bytes
    }

    /// Free byte capacity available for the producer without overwriting unread frames.
    pub fn available_write(&self) -> usize {
        self.capacity().saturating_sub(self.available_read())
    }

    /// Producer: push whole PCM frames from `src`, returning the byte count written
    /// (always a multiple of `frame_bytes`).
    pub fn push_slice(&self, src: &[u8]) -> usize {
        let src_frames = src.len() / self.frame_bytes;
        if src_frames == 0 {
            return 0;
        }
        let w = self.write_frames.load(Ordering::Relaxed);
        let r = self.read_frames.load(Ordering::Acquire);
        let used_frames = w.wrapping_sub(r);
        let free_frames = self.cap_frames.saturating_sub(used_frames);
        let to_write_frames = src_frames.min(free_frames);
        if to_write_frames == 0 {
            return 0;
        }

        let start_frame = w & self.frame_mask;
        let first_frames = to_write_frames.min(self.cap_frames - start_frame);
        let first_bytes = first_frames * self.frame_bytes;
        let second_bytes = (to_write_frames - first_frames) * self.frame_bytes;
        let start_byte = start_frame * self.frame_bytes;

        // SAFETY: Producer exclusively owns `[w .. w + to_write_frames)` because `to_write_frames <= free_frames`.
        unsafe {
            let base = self.buf.as_ptr() as *mut u8;
            std::ptr::copy_nonoverlapping(src.as_ptr(), base.add(start_byte), first_bytes);
            if second_bytes > 0 {
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first_bytes), base, second_bytes);
            }
        }

        self.write_frames
            .store(w.wrapping_add(to_write_frames), Ordering::Release);
        to_write_frames * self.frame_bytes
    }

    /// Consumer (real-time audio callback): copy exact buffered integer PCM frames into `dst`.
    /// Any remaining bytes on underrun (or flush) are zero-filled (`0x00` = digital silence).
    /// Returns the number of genuine PCM bytes copied (always a multiple of `frame_bytes`).
    pub fn pop_or_silence(&self, dst: &mut [u8]) -> usize {
        if dst.is_empty() {
            return 0;
        }

        if self.flush_requested.swap(false, Ordering::AcqRel) {
            let w = self.write_frames.load(Ordering::Acquire);
            self.read_frames.store(w, Ordering::Release);
            dst.fill(0);
            return 0;
        }

        let dst_frames = dst.len() / self.frame_bytes;
        let r = self.read_frames.load(Ordering::Relaxed);
        let w = self.write_frames.load(Ordering::Acquire);
        let avail_frames = w.wrapping_sub(r);
        let to_read_frames = dst_frames.min(avail_frames);
        let to_read_bytes = to_read_frames * self.frame_bytes;

        if to_read_frames > 0 {
            let start_frame = r & self.frame_mask;
            let first_frames = to_read_frames.min(self.cap_frames - start_frame);
            let first_bytes = first_frames * self.frame_bytes;
            let second_bytes = (to_read_frames - first_frames) * self.frame_bytes;
            let start_byte = start_frame * self.frame_bytes;

            // SAFETY: Consumer exclusively reads `[r .. r + to_read_frames)` synchronized by Acquire load of `w`.
            unsafe {
                let base = self.buf.as_ptr() as *const u8;
                std::ptr::copy_nonoverlapping(base.add(start_byte), dst.as_mut_ptr(), first_bytes);
                if second_bytes > 0 {
                    std::ptr::copy_nonoverlapping(
                        base,
                        dst.as_mut_ptr().add(first_bytes),
                        second_bytes,
                    );
                }
            }
            self.read_frames
                .store(r.wrapping_add(to_read_frames), Ordering::Release);
        }

        if to_read_bytes < dst.len() {
            dst[to_read_bytes..].fill(0);
        }
        to_read_bytes
    }

    /// Request an immediate race-free flush on the next consumer callback (used by `drop_immediately`).
    pub fn request_flush(&self) {
        self.flush_requested.store(true, Ordering::Release);
    }

    /// Synchronously clear the buffer when the consumer is already stopped.
    pub fn reset_when_stopped(&self) {
        self.flush_requested.store(false, Ordering::Release);
        self.read_frames.store(0, Ordering::Release);
        self.write_frames.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_buffer_bit_exact_wraparound_and_flush() {
        let rb = PcmRingBuffer::with_capacity_at_least(4096, 4);
        assert_eq!(rb.capacity(), 4096);
        assert_eq!(rb.capacity() % 4, 0);

        let mut expected = Vec::new();
        let mut observed = Vec::new();
        for round in 0u32..10 {
            let mut chunk = vec![0u8; 1500];
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = ((round as usize * 31 + i * 7) & 0xFF) as u8;
            }
            let written = rb.push_slice(&chunk);
            assert_eq!(written, chunk.len());
            expected.extend_from_slice(&chunk);

            let mut out = vec![0u8; 1500];
            let read = rb.pop_or_silence(&mut out);
            assert_eq!(read, 1500);
            observed.extend_from_slice(&out);
        }
        assert_eq!(
            observed, expected,
            "every single PCM byte must survive wraparound bit-identically"
        );
        assert_eq!(rb.available_read(), 0);

        // Underrun fills tail with exact digital silence (0x00) on frame boundary
        assert_eq!(rb.push_slice(&[0xAA, 0xBB, 0xCC, 0xDD]), 4);
        let mut tail = vec![0xFFu8; 8];
        let got = rb.pop_or_silence(&mut tail);
        assert_eq!(got, 4);
        assert_eq!(tail, vec![0xAA, 0xBB, 0xCC, 0xDD, 0x00, 0x00, 0x00, 0x00]);

        // Race-free flush clears queued frames immediately on next callback
        assert_eq!(rb.push_slice(&[1, 2, 3, 4]), 4);
        rb.request_flush();
        let mut flushed = vec![0xEEu8; 4];
        assert_eq!(rb.pop_or_silence(&mut flushed), 0);
        assert_eq!(flushed, vec![0, 0, 0, 0]);
        assert_eq!(rb.available_read(), 0);
    }

    #[test]
    fn test_ring_buffer_s24_3le_6byte_frame_alignment_across_wraparound_and_underrun() {
        // Stereo 24-bit packed PCM = 6 bytes per frame (not a divisor of powers of two).
        let frame_bytes = 6usize;
        let rb = PcmRingBuffer::with_capacity_at_least(4096, frame_bytes);
        assert_eq!(rb.capacity() % frame_bytes, 0);

        // Verify partial-frame writes are ignored so misaligned bytes can never enter the ring
        assert_eq!(rb.push_slice(&[0x11, 0x22, 0x33]), 0);
        assert_eq!(rb.available_read(), 0);

        // Fill near capacity and wrap repeatedly with distinct 6-byte stereo frames
        let mut expected = Vec::new();
        let mut observed = Vec::new();
        let mut frame_id: u32 = 1;
        for _ in 0..25 {
            let frames_this_round = 173; // coprime to power-of-two frame capacity
            let mut chunk = Vec::with_capacity(frames_this_round * frame_bytes);
            for _ in 0..frames_this_round {
                let id = frame_id.to_le_bytes();
                // Left 24-bit sample, Right 24-bit sample
                chunk.extend_from_slice(&[id[0], id[1], id[2], !id[0], !id[1], !id[2]]);
                frame_id += 1;
            }
            let written = rb.push_slice(&chunk);
            assert_eq!(written, chunk.len());
            assert_eq!(written % frame_bytes, 0);
            expected.extend_from_slice(&chunk);

            // Pop slightly fewer frames than written to exercise partial occupancy + wraparound
            let pop_frames = 150;
            let mut out = vec![0xEEu8; pop_frames * frame_bytes];
            let got = rb.pop_or_silence(&mut out);
            assert_eq!(got, pop_frames * frame_bytes);
            observed.extend_from_slice(&out);
        }

        // Drain remaining frames into an oversized buffer to verify underrun lands on frame boundary
        let remaining = rb.available_read();
        assert_eq!(remaining % frame_bytes, 0);
        let mut drain = vec![0xFFu8; remaining + frame_bytes * 3];
        let got = rb.pop_or_silence(&mut drain);
        assert_eq!(got, remaining);
        assert_eq!(got % frame_bytes, 0);
        observed.extend_from_slice(&drain[..got]);
        assert!(drain[got..].iter().all(|&b| b == 0));
        assert_eq!(observed, expected);
    }
}
