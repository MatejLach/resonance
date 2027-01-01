//! RASP (Resonance Audio Synchronization Protocol) continuous-clock hardware output engine.
//!
//! Drives local hardware DACs (ALSA `hw:X,Y`, CoreAudio Hog/Integer, WASAPI Exclusive) and
//! `resonance-bridge` endpoints through one shared sample-accurate audio engine:
//! - **Deferred hardware readiness**: Opens the DAC locked to exact native sample rate &
//!   integer bit depth, primes and starts DMA clocking digital silence, and reports live
//!   hardware delay (`snd_pcm_delay` / CoreAudio / WASAPI) only once DMA is active.
//! - **Sample-exact scheduled start**: Splices `sample_index = 0` into the already-clocking
//!   DMA ring with exact leading silence frames (`N_pad`), landing within <= 0.5 sample.
//! - **Elected DAC Clock Master**: Solo zones and multi-room Clock Masters bypass all drift
//!   compensation and stream untouched integer PCM clocked purely by the DAC crystal.
//! - **Continuous follower PLL**: Followers track Master `ClockAnchor` broadcasts locally
//!   using a critically damped PI controller (filtering 1 ms USB UAC2 delay quantization)
//!   driving either smooth cubic-Hermite Micro-ASRC (±300 ppm, with an 8 ms linear fade-in
//!   when jumping past >25 ms offset edits and a 4 ms linear fade-in on `ResumeAt`) or sparse
//!   zero-crossing integer-frame slip.

use crate::dsp::{decode_pcm_bytes_to_f64, encode_f64_to_pcm_bytes};
use crate::metering::MeterAnalyzer;
use crate::platform::{HardwareSink, negotiate_bit_perfect_format, open_hardware_sink};
use resonance_core::{
    AudioFormatSpec, AudioMeterSnapshot, BitPerfectPcmFormat, BitPerfectVerdict, PlaybackStatus,
    ResonanceError, Result, SignalPath, SignalPathStage, SignalStageStatus,
};
use resonance_protocol::rasp::{
    CHUNK_FLAG_END_OF_STREAM, RaspAudioChunk, RaspClockAnchor, RaspControlCmd, RaspDriftMode,
    RaspEndpointTelemetry, RaspRole, RaspStartAt, RaspStreamReady, RaspStreamSetup,
    TELEMETRY_FLAG_DAC_CLOCKING, TELEMETRY_FLAG_GAPLESS_ADVANCED, TELEMETRY_FLAG_TRACK_FINISHED,
    raw_monotonic_ns,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tracing::{debug, warn};

/// Factory creating a [`HardwareSink`] locked to `(spec, require_exclusive)`.
pub type RaspSinkFactory =
    Arc<dyn Fn(&AudioFormatSpec, bool) -> Result<Box<dyn HardwareSink>> + Send + Sync>;

/// Maximum buffered audio frames queued per endpoint (~4 seconds at 192 kHz = 768k frames,
/// capped dynamically to ~4 seconds of the active sample rate).
const MAX_BUFFER_SECONDS: u64 = 4;

/// Target audio-thread write slice duration in milliseconds (~8 ms keeps ALSA/CoreAudio
/// responsive to Pause/Stop/StartAt splicing without excessive wakeups).
const SLICE_MS: u64 = 8;

/// Maximum Micro-ASRC rate modulation (±300 ppm ≈ 0.5 cents, far below human pitch JND).
const MAX_ASRC_PPM: f64 = 300.0;
const MAX_INTEGRATOR_PPM: f64 = 200.0;
const PI_KP_PPM_PER_MS: f64 = 80.0;
const PI_KI_PPM_PER_MS_S: f64 = 20.0;
const LARGE_PHASE_JUMP_MS: f64 = 25.0;
const SPARSE_SLIP_DEADBAND_MS: f64 = 0.5;
const SPARSE_SLIP_MIN_COOLDOWN_FRAMES: u64 = 800;

// -----------------------------------------------------------------------------
// Virtual Hardware Clock Sink (Deterministic Cross-Crate RASP Verification)
// -----------------------------------------------------------------------------

/// Acoustic event log captured by [`VirtualClockSink`] so tests can assert exact
/// microsecond start skew and steady-state phase alignment across simulated DAC crystals.
#[derive(Debug, Default)]
pub struct VirtualAcousticLog {
    /// `raw_monotonic_ns()` when the first non-zero audio sample emerged from the DAC output.
    pub first_audio_emerge_ns: Option<u64>,
    /// Total frames written into the virtual DMA ring since open.
    pub total_frames_written: u64,
    /// Total silence frames written before the first non-zero audio sample.
    pub leading_silence_frames: u64,
    /// Sample rate locked on the sink.
    pub sample_rate: u32,
    /// Simulated hardware crystal skew in ppm.
    pub clock_skew_ppm: f64,
    /// Timestamp when DMA actually started clocking (after `start_threshold` prefill).
    pub dma_started_ns: Option<u64>,
    /// Number of times the sink was closed/dropped.
    pub drop_count: u64,
    /// Latest acoustic audio frame played (total non-silence frames drained so far).
    pub last_drained_total_frames: u64,
    /// Recent `(raw_ns, first_channel_sample_i32)` pairs for non-zero frames emerging at DMA head.
    pub first_nonzero_sample: Option<i32>,
    /// First 64 KiB of integer PCM bytes written starting from the first non-zero audio frame
    /// (excluding leading synchronization silence) for bit-exact regression assertions.
    pub captured_audio_pcm: Vec<u8>,
}

/// Real-time-paced virtual hardware DAC simulator with configurable quartz crystal skew (ppm)
/// and DMA buffer depth (ms).
pub struct VirtualClockSink {
    spec: AudioFormatSpec,
    format: BitPerfectPcmFormat,
    verified_exclusive: bool,
    unity_volume: bool,
    clock_skew_ppm: f64,
    dma_ring_frames: u64,
    start_threshold_frames: u64,
    dma_started_ns: Option<u64>,
    total_frames_written: u64,
    saw_nonzero: bool,
    log: Arc<Mutex<VirtualAcousticLog>>,
}

impl VirtualClockSink {
    pub fn new(
        spec: AudioFormatSpec,
        supported_formats: &[BitPerfectPcmFormat],
        clock_skew_ppm: f64,
        dma_ring_ms: u32,
        verified_exclusive: bool,
        log: Arc<Mutex<VirtualAcousticLog>>,
    ) -> Result<Self> {
        let format = negotiate_bit_perfect_format(spec.bit_depth, supported_formats)?;
        let sr = spec.sample_rate.max(1) as u64;
        // Shared CI VMs routinely preempt non-RT test threads for 20-40 ms; give the
        // virtual DMA ring extra headroom under `CI` while preserving relative latency
        // divergence between endpoints so tests do not hit spurious virtual XRUNs.
        let effective_dma_ms = if std::env::var_os("CI").is_some() {
            dma_ring_ms.max(10).saturating_add(64)
        } else {
            dma_ring_ms.max(10)
        };
        let dma_ring_frames = ((sr * effective_dma_ms as u64) / 1_000).max(256);
        let prime_cap_frames = ((sr * 12) / 1_000).max(128);
        let start_threshold_frames = (dma_ring_frames / 4).min(prime_cap_frames).max(128);
        if let Ok(mut g) = log.lock() {
            g.sample_rate = spec.sample_rate;
            g.clock_skew_ppm = clock_skew_ppm;
            g.total_frames_written = 0;
            g.leading_silence_frames = 0;
            g.first_audio_emerge_ns = None;
            g.dma_started_ns = None;
            g.first_nonzero_sample = None;
            g.captured_audio_pcm.clear();
        }
        Ok(Self {
            spec,
            format,
            verified_exclusive,
            unity_volume: true,
            clock_skew_ppm,
            dma_ring_frames,
            start_threshold_frames,
            dma_started_ns: None,
            total_frames_written: 0,
            saw_nonzero: false,
            log,
        })
    }

    fn effective_rate_hz(&self) -> f64 {
        (self.spec.sample_rate.max(1) as f64) * (1.0 + self.clock_skew_ppm * 1e-6)
    }

    fn drained_frames(&self, now_ns: u64) -> u64 {
        let Some(started) = self.dma_started_ns else {
            return 0;
        };
        let elapsed_s = (now_ns.saturating_sub(started) as f64) * 1e-9;
        let raw = (elapsed_s * self.effective_rate_hz()).floor().max(0.0) as u64;
        raw.min(self.total_frames_written)
    }
}

impl Drop for VirtualClockSink {
    fn drop(&mut self) {
        if let Ok(mut g) = self.log.lock() {
            g.drop_count = g.drop_count.saturating_add(1);
        }
    }
}

impl HardwareSink for VirtualClockSink {
    fn negotiated_format(&self) -> BitPerfectPcmFormat {
        self.format
    }

    fn locked_sample_rate(&self) -> u32 {
        self.spec.sample_rate
    }

    fn device_description(&self) -> String {
        format!(
            "Virtual Clock DAC ({}, {} Hz, {:+.1} ppm, {} ms DMA)",
            self.format,
            self.spec.sample_rate,
            self.clock_skew_ppm,
            (self.dma_ring_frames * 1_000) / self.spec.sample_rate.max(1) as u64
        )
    }

    fn is_verified_exclusive(&self) -> bool {
        self.verified_exclusive
    }

    fn is_unity_volume(&self) -> bool {
        self.unity_volume
    }

    fn write_interleaved_bytes(&mut self, data: &[u8]) -> Result<()> {
        let bps = self.format.bytes_per_sample();
        let ch = self.spec.channels.max(1) as usize;
        let frame_bytes = (bps * ch).max(1);
        let frames = (data.len() / frame_bytes) as u64;
        if frames == 0 {
            return Ok(());
        }

        // Pace like blocking `snd_pcm_writei` when DMA ring is full.
        loop {
            let now_ns = raw_monotonic_ns();
            if let Some(started) = self.dma_started_ns {
                let elapsed_s = (now_ns.saturating_sub(started) as f64) * 1e-9;
                let raw = (elapsed_s * self.effective_rate_hz()).floor().max(0.0) as u64;
                if raw > self.total_frames_written {
                    // Virtual DMA ring ran dry during an OS scheduler stall (XRUN): those
                    // elapsed hardware ticks emitted silence, so advance the write head to
                    // `raw` rather than burst-dumping future writes in 0 ms to catch up.
                    self.total_frames_written = raw;
                }
            }
            let queued = self
                .total_frames_written
                .saturating_sub(self.drained_frames(now_ns));
            if self.dma_started_ns.is_none() || queued == 0 || queued + frames <= self.dma_ring_frames
            {
                break;
            }
            let excess = (queued + frames).saturating_sub(self.dma_ring_frames);
            let wait_ns = ((excess as f64) / self.effective_rate_hz() * 1e9)
                .ceil()
                .clamp(500_000.0, 20_000_000.0) as u64;
            std::thread::sleep(Duration::from_nanos(wait_ns));
        }

        let start_frame = self.total_frames_written;
        self.total_frames_written = self.total_frames_written.saturating_add(frames);

        if self.dma_started_ns.is_none() && self.total_frames_written >= self.start_threshold_frames
        {
            let now = raw_monotonic_ns();
            self.dma_started_ns = Some(now);
            if let Ok(mut g) = self.log.lock() {
                g.dma_started_ns = Some(now);
            }
        }

        let mut capture_start_byte: Option<usize> = if self.saw_nonzero { Some(0) } else { None };
        if !self.saw_nonzero {
            for f in 0..(frames as usize) {
                let off = f * frame_bytes;
                let slice = &data[off..off + frame_bytes];
                if slice.iter().any(|&b| b != 0) {
                    self.saw_nonzero = true;
                    capture_start_byte = Some(off);
                    let first_audio_frame = start_frame + f as u64;
                    let emerge_ns = self.dma_started_ns.map(|started| {
                        started
                            + (((first_audio_frame as f64) / self.effective_rate_hz()) * 1e9)
                                .round() as u64
                    });
                    let sample0 = match self.format {
                        BitPerfectPcmFormat::S16Le if slice.len() >= 2 => {
                            i16::from_le_bytes([slice[0], slice[1]]) as i32
                        }
                        BitPerfectPcmFormat::S32Le
                        | BitPerfectPcmFormat::S24In32LowLe
                        | BitPerfectPcmFormat::S24In32HighLe
                            if slice.len() >= 4 =>
                        {
                            i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])
                        }
                        _ => slice[0] as i32,
                    };
                    if let Ok(mut g) = self.log.lock() {
                        g.leading_silence_frames = first_audio_frame;
                        g.first_audio_emerge_ns = emerge_ns;
                        g.first_nonzero_sample = Some(sample0);
                    }
                    break;
                }
            }
        }

        if let Ok(mut g) = self.log.lock() {
            if let Some(start_b) = capture_start_byte {
                const MAX_CAPTURE_BYTES: usize = 65_536;
                if g.captured_audio_pcm.len() < MAX_CAPTURE_BYTES && start_b < data.len() {
                    let rem = MAX_CAPTURE_BYTES - g.captured_audio_pcm.len();
                    let take = rem.min(data.len() - start_b);
                    g.captured_audio_pcm
                        .extend_from_slice(&data[start_b..start_b + take]);
                }
            }
            g.total_frames_written = self.total_frames_written;
            g.last_drained_total_frames = self.drained_frames(raw_monotonic_ns());
        }
        Ok(())
    }

    fn drain(&mut self) -> Result<()> {
        let now_ns = raw_monotonic_ns();
        let remaining = self
            .total_frames_written
            .saturating_sub(self.drained_frames(now_ns));
        if remaining > 0 {
            let wait_ns = ((remaining as f64) / self.effective_rate_hz() * 1e9)
                .min(250_000_000.0) as u64;
            std::thread::sleep(Duration::from_nanos(wait_ns));
        }
        Ok(())
    }

    fn drop_immediately(&mut self) -> Result<()> {
        self.dma_started_ns = None;
        self.total_frames_written = 0;
        Ok(())
    }

    fn flush_for_reuse(&mut self) -> Result<()> {
        self.dma_started_ns = None;
        self.total_frames_written = 0;
        Ok(())
    }

    fn queued_delay_frames(&self) -> Option<u64> {
        let now = raw_monotonic_ns();
        Some(
            self.total_frames_written
                .saturating_sub(self.drained_frames(now)),
        )
    }

    fn startup_latency_ms(&self) -> u32 {
        ((self.start_threshold_frames * 1_000) / self.spec.sample_rate.max(1) as u64) as u32
    }
}

// -----------------------------------------------------------------------------
// Bit-Exact Integer PCM Repacking (Zero Float Conversion)
// -----------------------------------------------------------------------------

/// Convert interleaved integer PCM from `src_fmt` to `dst_fmt` without bit truncation or
/// floating-point conversion. Widening 16/24-bit integer values into wider containers pads
/// LSBs with zeros (mathematically bit-identical).
pub fn repack_integer_pcm(
    src: &[u8],
    src_fmt: BitPerfectPcmFormat,
    dst_fmt: BitPerfectPcmFormat,
    out: &mut Vec<u8>,
) -> Result<()> {
    out.clear();
    if src_fmt == dst_fmt {
        out.extend_from_slice(src);
        return Ok(());
    }
    if !dst_fmt.preserves_bit_depth(src_fmt.significant_bits()) {
        return Err(ResonanceError::BitPerfectBlocked(format!(
            "cannot narrow integer PCM from {src_fmt} to {dst_fmt}"
        )));
    }
    let src_bps = src_fmt.bytes_per_sample();
    let dst_bps = dst_fmt.bytes_per_sample();
    let samples = src.len() / src_bps;
    out.reserve(samples * dst_bps);

    for chunk in src.chunks_exact(src_bps) {
        // Normalize to left-aligned signed i32 (MSB in bit 31), then pack losslessly.
        let left_aligned: i32 = match src_fmt {
            BitPerfectPcmFormat::S16Le => (i16::from_le_bytes([chunk[0], chunk[1]]) as i32) << 16,
            BitPerfectPcmFormat::S24_3Le => {
                i32::from_le_bytes([0, chunk[0], chunk[1], chunk[2]])
            }
            BitPerfectPcmFormat::S24In32LowLe => {
                let s24 = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                s24 << 8
            }
            BitPerfectPcmFormat::S24In32HighLe | BitPerfectPcmFormat::S32Le => {
                i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
            }
        };

        match dst_fmt {
            BitPerfectPcmFormat::S16Le => {
                let v = (left_aligned >> 16) as i16;
                out.extend_from_slice(&v.to_le_bytes());
            }
            BitPerfectPcmFormat::S24_3Le => {
                let b = left_aligned.to_le_bytes();
                out.extend_from_slice(&[b[1], b[2], b[3]]);
            }
            BitPerfectPcmFormat::S24In32LowLe => {
                let v = left_aligned >> 8;
                out.extend_from_slice(&v.to_le_bytes());
            }
            BitPerfectPcmFormat::S24In32HighLe | BitPerfectPcmFormat::S32Le => {
                out.extend_from_slice(&left_aligned.to_le_bytes());
            }
        }
    }
    Ok(())
}

// -----------------------------------------------------------------------------
// Follower Micro-ASRC (4-Tap Cubic Hermite Fractional Resampler) & PI Servo
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CubicHermiteAsrc {
    channels: usize,
    /// Pending source samples in `f64`, interleaved by `channels`.
    ring: VecDeque<f64>,
    /// Fractional read cursor within `ring` (in frames, `>= 1.0` when history is primed).
    frac_frame: f64,
    primed: bool,
}

impl CubicHermiteAsrc {
    fn new(channels: usize) -> Self {
        Self {
            channels: channels.max(1),
            ring: VecDeque::with_capacity(4096 * channels.max(1)),
            frac_frame: 0.0,
            primed: false,
        }
    }

    fn reset(&mut self) {
        self.ring.clear();
        self.frac_frame = 0.0;
        self.primed = false;
    }

    fn push_f64(&mut self, interleaved: &[f64]) {
        if !self.primed && interleaved.len() >= self.channels {
            // Seed 1 history frame before sample 0 so cubic stencil `[i-1, i, i+1, i+2]` starts cleanly.
            self.ring.extend(interleaved.iter().take(self.channels).copied());
            self.frac_frame = 1.0;
            self.primed = true;
        }
        self.ring.extend(interleaved.iter().copied());
    }

    fn available_source_frames(&self) -> usize {
        self.ring.len() / self.channels
    }

    /// Generate up to `target_out_frames` at fractional source step `step_per_out`
    /// (`1.0 + rate_adjust_ppm * 1e-6`), returning `(frames_generated, source_frames_consumed_f64)`.
    fn render(&mut self, target_out_frames: usize, step_per_out: f64, out: &mut Vec<f64>) -> (usize, f64) {
        out.clear();
        let ch = self.channels;
        let step = step_per_out.clamp(0.999, 1.001);
        let mut produced = 0usize;
        let mut consumed_f64 = 0.0f64;

        while produced < target_out_frames {
            let total_frames = self.ring.len() / ch;
            let idx = self.frac_frame.floor() as usize;
            if idx < 1 || idx + 2 >= total_frames {
                break;
            }
            let t = self.frac_frame - (idx as f64);
            let t2 = t * t;
            let t3 = t2 * t;

            for c in 0..ch {
                let y0 = self.ring[(idx - 1) * ch + c];
                let y1 = self.ring[idx * ch + c];
                let y2 = self.ring[(idx + 1) * ch + c];
                let y3 = self.ring[(idx + 2) * ch + c];

                // Catmull-Rom / cubic Hermite interpolation (C1 smooth, flat passband for ±300 ppm).
                let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
                let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
                let a2 = -0.5 * y0 + 0.5 * y2;
                let a3 = y1;
                let sample = ((a0 * t3) + (a1 * t2) + (a2 * t) + a3).clamp(-1.0, 1.0);
                out.push(sample);
            }

            self.frac_frame += step;
            consumed_f64 += step;
            produced += 1;

            // Retire old frames no longer needed by the `[idx-1 ..= idx+2]` stencil.
            let drop_frames = (self.frac_frame.floor() as usize).saturating_sub(1);
            if drop_frames >= 64 {
                self.ring.drain(0..(drop_frames * ch));
                self.frac_frame -= drop_frames as f64;
            }
        }

        (produced, consumed_f64)
    }
}

#[derive(Debug, Clone)]
struct FollowerPllState {
    anchor: Option<RaspClockAnchor>,
    filtered_err_ms: f64,
    integrator_ppm: f64,
    active_ppm: f64,
    large_err_streak: u8,
    frames_since_slip: u64,
}

impl FollowerPllState {
    fn new() -> Self {
        Self {
            anchor: None,
            filtered_err_ms: 0.0,
            integrator_ppm: 0.0,
            active_ppm: 0.0,
            large_err_streak: 0,
            frames_since_slip: SPARSE_SLIP_MIN_COOLDOWN_FRAMES,
        }
    }

    fn reset_loop(&mut self) {
        self.filtered_err_ms = 0.0;
        self.integrator_ppm = 0.0;
        self.active_ppm = 0.0;
        self.large_err_streak = 0;
    }

    fn expected_sample_at(&self, now_ns: u64, sample_rate: u32, static_offset_ns: i64) -> Option<f64> {
        let a = self.anchor?;
        let eff_offset = if static_offset_ns != 0 {
            static_offset_ns
        } else {
            a.static_offset_ns
        };
        let dt_ns = (now_ns as i128) - (eff_offset as i128) - (a.anchor_endpoint_ns as i128);
        let dt_s = (dt_ns as f64) * 1e-9;
        let rate = (sample_rate.max(1) as f64) * (1.0 + a.master_skew_ppm * 1e-6);
        Some(a.anchor_sample_index as f64 + dt_s * rate)
    }

    /// Update PI loop with current acoustic phase error (`actual - expected`, ms).
    /// Returns `Some(target_jump_delta_samples)` if sustained large error requires a crossfade jump.
    fn update(&mut self, raw_err_ms: f64, slice_s: f64, sample_rate: u32) -> Option<f64> {
        if !raw_err_ms.is_finite() {
            return None;
        }
        // Smooth out 1 ms USB UAC2 `snd_pcm_delay` quantization jitter.
        let alpha = if self.filtered_err_ms == 0.0 { 0.5 } else { 0.18 };
        self.filtered_err_ms = (1.0 - alpha) * self.filtered_err_ms + alpha * raw_err_ms;

        if self.filtered_err_ms.abs() > LARGE_PHASE_JUMP_MS {
            self.large_err_streak = self.large_err_streak.saturating_add(1);
            if self.large_err_streak >= 3 {
                let delta_samples = -self.filtered_err_ms * (sample_rate as f64) / 1_000.0;
                self.reset_loop();
                return Some(delta_samples);
            }
        } else {
            self.large_err_streak = 0;
        }

        // Positive err_ms = follower is ahead -> negative rate_adjust_ppm slows consumption.
        self.integrator_ppm = (self.integrator_ppm + PI_KI_PPM_PER_MS_S * self.filtered_err_ms * slice_s)
            .clamp(-MAX_INTEGRATOR_PPM, MAX_INTEGRATOR_PPM);
        self.active_ppm = (-(PI_KP_PPM_PER_MS * self.filtered_err_ms + self.integrator_ppm))
            .clamp(-MAX_ASRC_PPM, MAX_ASRC_PPM);
        None
    }
}

/// Apply at most one zero-crossing / lowest-slope integer frame drop (`delta_frames > 0`) or
/// duplicate (`delta_frames < 0`) to interleaved integer PCM bytes.
fn apply_sparse_integer_slip(
    pcm: &mut Vec<u8>,
    frame_bytes: usize,
    fmt: BitPerfectPcmFormat,
    channels: usize,
    advance_source: bool,
) {
    let total_frames = pcm.len() / frame_bytes;
    if total_frames < 4 {
        return;
    }
    let bps = fmt.bytes_per_sample();
    let sample_at = |frame: usize| -> i64 {
        let base = frame * frame_bytes;
        let mut acc = 0i64;
        for c in 0..channels.min(2) {
            let off = base + c * bps;
            let v: i64 = match fmt {
                BitPerfectPcmFormat::S16Le => {
                    (i16::from_le_bytes([pcm[off], pcm[off + 1]]) as i64) << 16
                }
                BitPerfectPcmFormat::S24_3Le => {
                    i32::from_le_bytes([0, pcm[off], pcm[off + 1], pcm[off + 2]]) as i64
                }
                BitPerfectPcmFormat::S24In32LowLe => {
                    (i32::from_le_bytes([pcm[off], pcm[off + 1], pcm[off + 2], pcm[off + 3]]) << 8)
                        as i64
                }
                BitPerfectPcmFormat::S24In32HighLe | BitPerfectPcmFormat::S32Le => {
                    i32::from_le_bytes([pcm[off], pcm[off + 1], pcm[off + 2], pcm[off + 3]]) as i64
                }
            };
            acc += v.abs();
        }
        acc
    };

    // Pick the quietest-slope interior frame to make the 1-frame slip inaudible.
    let mut best_idx = total_frames / 2;
    let mut best_cost = i64::MAX;
    for i in 1..(total_frames - 1) {
        let cost = (sample_at(i) - sample_at(i - 1)).abs() + (sample_at(i + 1) - sample_at(i)).abs();
        if cost < best_cost {
            best_cost = cost;
            best_idx = i;
        }
    }

    let byte_off = best_idx * frame_bytes;
    if advance_source {
        pcm.drain(byte_off..(byte_off + frame_bytes));
    } else {
        let dup = pcm[byte_off..(byte_off + frame_bytes)].to_vec();
        pcm.splice(byte_off..byte_off, dup);
    }
}

// -----------------------------------------------------------------------------
// Acoustic-Aligned Meter Delay Queue
// -----------------------------------------------------------------------------

fn silent_rasp_meter_snapshot() -> AudioMeterSnapshot {
    AudioMeterSnapshot {
        live_hardware_tap: true,
        ..AudioMeterSnapshot::default()
    }
}

struct RaspMeterDelayQueue {
    entries: VecDeque<(u64, AudioMeterSnapshot)>,
    latest: AudioMeterSnapshot,
}

impl RaspMeterDelayQueue {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(64),
            latest: silent_rasp_meter_snapshot(),
        }
    }

    fn reset(&mut self) {
        self.entries.clear();
        self.latest = silent_rasp_meter_snapshot();
    }

    fn push(&mut self, written_frame_end: u64, snap: AudioMeterSnapshot) {
        if self.entries.len() >= 128 {
            self.entries.pop_front();
        }
        self.entries.push_back((written_frame_end, snap));
    }

    fn pop_for_acoustic_frame(&mut self, acoustic_frame: u64) -> AudioMeterSnapshot {
        while let Some((end_frame, _)) = self.entries.front() {
            if *end_frame <= acoustic_frame {
                if let Some((_, snap)) = self.entries.pop_front() {
                    self.latest = snap;
                }
            } else {
                break;
            }
        }
        self.latest.clone()
    }
}

// -----------------------------------------------------------------------------
// RASP Endpoint Engine (Dedicated Continuous-Clock Audio Thread)
// -----------------------------------------------------------------------------

enum EngineCmd {
    Setup {
        setup: RaspStreamSetup,
        reply: oneshot::Sender<RaspStreamReady>,
    },
    Chunk(RaspAudioChunk),
    StartAt(RaspStartAt),
    ClockAnchor(RaspClockAnchor),
    Control(RaspControlCmd),
    Shutdown,
}

/// Async handle controlling a dedicated RASP audio thread for a single hardware DAC.
#[derive(Clone)]
pub struct RaspEndpointHandle {
    tx: mpsc::Sender<EngineCmd>,
    telemetry_rx: watch::Receiver<RaspEndpointTelemetry>,
    signal_path: Arc<Mutex<Option<SignalPath>>>,
    duration_ms: Arc<std::sync::atomic::AtomicU64>,
    label: String,
}

impl RaspEndpointHandle {
    /// Spawn a RASP engine bound to a real OS hardware DAC (`hw:X,Y`, CoreAudio, WASAPI).
    pub fn spawn(hw_device_path: String) -> Self {
        let path_for_factory = hw_device_path.clone();
        let factory: RaspSinkFactory = Arc::new(move |spec, req_excl| {
            open_hardware_sink(&path_for_factory, spec, req_excl)
        });
        Self::spawn_with_factory(hw_device_path, factory)
    }

    /// Spawn a RASP engine backed by a custom [`RaspSinkFactory`] (used by tests & virtual DACs).
    pub fn spawn_with_factory(label: String, factory: RaspSinkFactory) -> Self {
        let (tx, rx) = mpsc::channel::<EngineCmd>();
        let initial_tel = RaspEndpointTelemetry {
            stream_id: 0,
            endpoint_raw_ns: raw_monotonic_ns(),
            played_sample_index: 0,
            written_sample_index: 0,
            hw_delay_ns: 0,
            buffered_frames: 0,
            drift_ms: 0.0,
            active_ppm: 0.0,
            status: PlaybackStatus::Stopped,
            flags: 0,
            meters: AudioMeterSnapshot::default(),
        };
        let (tel_tx, tel_rx) = watch::channel(initial_tel);
        let signal_path = Arc::new(Mutex::new(None));
        let duration_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sp_clone = Arc::clone(&signal_path);
        let dur_clone = Arc::clone(&duration_ms);
        let thread_label = label.clone();

        let _ = std::thread::Builder::new()
            .name(format!("rasp-dac-{}", label.chars().take(16).collect::<String>()))
            .spawn(move || {
                run_rasp_audio_thread(thread_label, factory, rx, tel_tx, sp_clone, dur_clone);
            });

        Self {
            tx,
            telemetry_rx: tel_rx,
            signal_path,
            duration_ms,
            label,
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    /// Open hardware DAC, prime silence pre-roll, and return deferred [`RaspStreamReady`].
    pub async fn setup_stream(&self, setup: RaspStreamSetup) -> Result<RaspStreamReady> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(EngineCmd::Setup {
                setup,
                reply: reply_tx,
            })
            .map_err(|_| ResonanceError::AudioHardware("RASP audio thread stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| ResonanceError::AudioHardware("RASP audio thread dropped setup reply".into()))
    }

    pub fn push_chunk(&self, chunk: RaspAudioChunk) -> Result<()> {
        self.tx
            .send(EngineCmd::Chunk(chunk))
            .map_err(|_| ResonanceError::AudioHardware("RASP audio thread stopped".into()))
    }

    pub fn start_at(&self, start: RaspStartAt) -> Result<()> {
        self.tx
            .send(EngineCmd::StartAt(start))
            .map_err(|_| ResonanceError::AudioHardware("RASP audio thread stopped".into()))
    }

    pub fn update_anchor(&self, anchor: RaspClockAnchor) {
        let _ = self.tx.send(EngineCmd::ClockAnchor(anchor));
    }

    pub fn send_control(&self, cmd: RaspControlCmd) -> Result<()> {
        self.tx
            .send(EngineCmd::Control(cmd))
            .map_err(|_| ResonanceError::AudioHardware("RASP audio thread stopped".into()))
    }

    pub fn stop_and_release(&self, stream_id: u32) {
        let _ = self
            .tx
            .send(EngineCmd::Control(RaspControlCmd::StopAndRelease {
                stream_id,
            }));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(EngineCmd::Shutdown);
    }

    pub fn latest_telemetry(&self) -> RaspEndpointTelemetry {
        self.telemetry_rx.borrow().clone()
    }

    pub fn subscribe_telemetry(&self) -> watch::Receiver<RaspEndpointTelemetry> {
        self.telemetry_rx.clone()
    }

    pub fn current_signal_path(&self) -> Option<SignalPath> {
        self.signal_path.lock().ok().and_then(|g| g.clone())
    }

    pub fn current_duration_ms(&self) -> u64 {
        self.duration_ms.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayMode {
    ClockingSilence,
    ScheduledStart {
        start_sample_index: u64,
        start_endpoint_ns: u64,
    },
    Playing,
    Paused,
}

struct ActiveRaspStream {
    setup: RaspStreamSetup,
    sink: Box<dyn HardwareSink>,
    hw_format: BitPerfectPcmFormat,
    wire_frame_bytes: usize,
    hw_frame_bytes: usize,
    mode: PlayMode,
    static_offset_ns: i64,
    /// Queued wire PCM chunks ordered by `sample_index`.
    chunks: VecDeque<RaspAudioChunk>,
    /// Current read offset (in frames) inside `chunks.front()`.
    front_frame_offset: usize,
    buffered_frames: u64,
    eos_received: bool,
    /// Continuous source sample cursor (in source frames) written to the DAC so far.
    source_cursor_f64: f64,
    /// Last discrete source frame index written to DAC.
    written_sample_index: u64,
    /// Total audio+silence frames written to the current open sink.
    dac_frames_written: u64,
    /// Acoustic played sample index (computed from `source_cursor - hw_delay_frames`).
    played_sample_index: u64,
    /// Sample index at which the current scheduled playout or resume begins.
    active_start_sample_index: u64,
    /// Optional 4 ms fade-in / fade-out envelope frames left (for click-free pause/jump).
    fade_in_remaining: usize,
    fade_in_total: usize,
    /// Pending gapless track boundaries `(sample_index, title, duration_ms)`.
    track_boundaries: VecDeque<(u64, String, u64)>,
    gapless_latched: bool,
    finished_latched: bool,
    /// Follower PLL & Micro-ASRC state (unused on SoloMaster / GroupMaster).
    pll: FollowerPllState,
    asrc: CubicHermiteAsrc,
    /// Read-only acoustic-aligned VU/spectrum metering.
    meter_analyzer: MeterAnalyzer,
    meter_prev: AudioMeterSnapshot,
    meter_delay: RaspMeterDelayQueue,
    /// Scratch buffers to keep the hot audio loop allocation-free.
    wire_slice_buf: Vec<u8>,
    hw_slice_buf: Vec<u8>,
    f64_in_buf: Vec<f64>,
    f64_out_buf: Vec<f64>,
    silence_buf: Vec<u8>,
}

impl ActiveRaspStream {
    fn slice_frames(&self) -> usize {
        ((self.setup.sample_rate.max(1) as u64 * SLICE_MS) / 1_000).clamp(64, 4096) as usize
    }

    fn hw_delay_frames(&self) -> u64 {
        self.sink.queued_delay_frames().unwrap_or(0)
    }

    fn hw_delay_ns(&self) -> u64 {
        let sr = self.setup.sample_rate.max(1) as u128;
        ((self.hw_delay_frames() as u128 * 1_000_000_000) / sr) as u64
    }

    fn push_chunk(&mut self, chunk: RaspAudioChunk) {
        if chunk.stream_id != self.setup.stream_id {
            return;
        }
        let max_frames = self.setup.sample_rate.max(1) as u64 * MAX_BUFFER_SECONDS;
        if chunk.flags & CHUNK_FLAG_END_OF_STREAM != 0 {
            self.eos_received = true;
        }
        let frames = (chunk.pcm_bytes.len() / self.wire_frame_bytes.max(1)) as u64;
        if frames > 0 {
            self.buffered_frames = self.buffered_frames.saturating_add(frames);
            self.chunks.push_back(chunk);
            while self.buffered_frames > max_frames && self.chunks.len() > 2 {
                if let Some(dropped) = self.chunks.pop_front() {
                    let df = (dropped.pcm_bytes.len() / self.wire_frame_bytes.max(1)) as u64;
                    self.buffered_frames = self.buffered_frames.saturating_sub(df);
                    self.front_frame_offset = 0;
                }
            }
        }
    }

    /// Discard buffered audio up to `target_sample_index` so playback resumes at the exact frame.
    fn seek_buffer_to(&mut self, target_sample_index: u64) {
        while let Some(front) = self.chunks.front() {
            let chunk_frames = (front.pcm_bytes.len() / self.wire_frame_bytes.max(1)) as u64;
            let chunk_end = front.sample_index.saturating_add(chunk_frames);
            if chunk_end <= target_sample_index {
                self.chunks.pop_front();
                self.buffered_frames = self
                    .buffered_frames
                    .saturating_sub(chunk_frames.saturating_sub(self.front_frame_offset as u64));
                self.front_frame_offset = 0;
            } else {
                let desired_off = target_sample_index.saturating_sub(front.sample_index) as usize;
                if desired_off > self.front_frame_offset {
                    let skip = (desired_off - self.front_frame_offset) as u64;
                    self.buffered_frames = self.buffered_frames.saturating_sub(skip);
                    self.front_frame_offset = desired_off;
                }
                break;
            }
        }
        self.source_cursor_f64 = target_sample_index as f64;
        self.written_sample_index = target_sample_index;
        self.asrc.reset();
    }

    /// Pop up to `wanted_frames` of contiguous wire PCM bytes into `self.wire_slice_buf`.
    fn pop_wire_frames(&mut self, wanted_frames: usize) -> usize {
        self.wire_slice_buf.clear();
        let mut taken = 0usize;
        while taken < wanted_frames {
            let Some(front) = self.chunks.front() else {
                break;
            };
            let chunk_frames = front.pcm_bytes.len() / self.wire_frame_bytes.max(1);
            if self.front_frame_offset >= chunk_frames {
                self.chunks.pop_front();
                self.front_frame_offset = 0;
                continue;
            }
            let avail = chunk_frames - self.front_frame_offset;
            let take = avail.min(wanted_frames - taken);
            let start_b = self.front_frame_offset * self.wire_frame_bytes;
            let end_b = start_b + take * self.wire_frame_bytes;
            self.wire_slice_buf
                .extend_from_slice(&front.pcm_bytes[start_b..end_b]);
            self.front_frame_offset += take;
            taken += take;
            self.buffered_frames = self.buffered_frames.saturating_sub(take as u64);
            if self.front_frame_offset >= chunk_frames {
                self.chunks.pop_front();
                self.front_frame_offset = 0;
            }
        }
        taken
    }

    fn write_silence_frames(&mut self, frames: usize) -> Result<()> {
        if frames == 0 {
            return Ok(());
        }
        let bytes_needed = frames * self.hw_frame_bytes;
        if self.silence_buf.len() < bytes_needed {
            self.silence_buf.resize(bytes_needed, 0);
        }
        self.sink
            .write_interleaved_bytes(&self.silence_buf[..bytes_needed])?;
        self.dac_frames_written = self.dac_frames_written.saturating_add(frames as u64);
        Ok(())
    }

    fn build_telemetry(&mut self) -> RaspEndpointTelemetry {
        let now_ns = raw_monotonic_ns();
        let hw_delay = self.hw_delay_frames();
        let sr = self.setup.sample_rate.max(1) as u128;
        let hw_delay_ns = ((hw_delay as u128 * 1_000_000_000) / sr) as u64;
        if self.mode == PlayMode::Playing {
            let acoustic_f64 = self.source_cursor_f64 - hw_delay as f64;
            self.played_sample_index = acoustic_f64.max(0.0).round() as u64;
        }

        let status = match self.mode {
            PlayMode::ClockingSilence | PlayMode::ScheduledStart { .. } => {
                PlaybackStatus::Buffering
            }
            PlayMode::Playing => PlaybackStatus::Playing,
            PlayMode::Paused => PlaybackStatus::Paused,
        };

        let mut flags = TELEMETRY_FLAG_DAC_CLOCKING;
        if self.finished_latched {
            flags |= TELEMETRY_FLAG_TRACK_FINISHED;
        }
        if self.gapless_latched {
            flags |= TELEMETRY_FLAG_GAPLESS_ADVANCED;
            self.gapless_latched = false;
        }

        let meters = if self.mode == PlayMode::Playing {
            self.meter_delay.pop_for_acoustic_frame(self.played_sample_index)
        } else {
            silent_rasp_meter_snapshot()
        };

        RaspEndpointTelemetry {
            stream_id: self.setup.stream_id,
            endpoint_raw_ns: now_ns,
            played_sample_index: self.played_sample_index,
            written_sample_index: self.written_sample_index,
            hw_delay_ns,
            buffered_frames: self.buffered_frames.min(u32::MAX as u64) as u32,
            drift_ms: self.pll.filtered_err_ms as f32,
            active_ppm: self.pll.active_ppm as f32,
            status,
            flags,
            meters,
        }
    }
}

fn build_rasp_signal_path(
    setup: &RaspStreamSetup,
    sink: &dyn HardwareSink,
    endpoint_label: &str,
) -> SignalPath {
    let source_fmt = AudioFormatSpec {
        codec: setup.source_codec,
        sample_rate: setup.sample_rate,
        bit_depth: setup.bit_depth,
        channels: setup.channels,
    };
    let output_fmt = AudioFormatSpec {
        codec: resonance_core::AudioCodec::Wav,
        sample_rate: sink.locked_sample_rate(),
        bit_depth: setup.bit_depth,
        channels: setup.channels,
    };
    let exclusive = sink.is_verified_exclusive();
    let unity = sink.is_unity_volume();

    let mut stages = Vec::new();
    if setup.upstream_stages.is_empty() {
        stages.push(SignalPathStage {
            name: "Source Stream".into(),
            detail: format!("{} ({})", source_fmt.display_badge(), setup.track_title),
            status: if source_fmt.is_lossless() {
                SignalStageStatus::BitPerfect
            } else {
                SignalStageStatus::NonBitPerfect
            },
        });
    } else {
        stages.extend(setup.upstream_stages.clone());
    }

    match (setup.role, setup.drift_mode) {
        (RaspRole::SoloMaster, _) => {
            stages.push(SignalPathStage {
                name: "RASP Transport".into(),
                detail: format!(
                    "Sample-indexed integer PCM ({}) — DAC Clock Master",
                    setup.wire_pcm_format
                ),
                status: SignalStageStatus::BitPerfect,
            });
        }
        (RaspRole::GroupMaster, _) => {
            stages.push(SignalPathStage {
                name: "RASP Group Clock Master".into(),
                detail: format!(
                    "Untouched DAC crystal clock ({}) anchoring synchronized group",
                    setup.wire_pcm_format
                ),
                status: SignalStageStatus::BitPerfect,
            });
        }
        (RaspRole::GroupFollower, RaspDriftMode::MicroAsrc) => {
            stages.push(SignalPathStage {
                name: "RASP Synced Follower".into(),
                detail: "Micro-ASRC continuous clock lock (±300 ppm max) to Group Clock Master"
                    .into(),
                status: SignalStageStatus::NonBitPerfect,
            });
        }
        (RaspRole::GroupFollower, RaspDriftMode::SparseZeroCrossSlip) => {
            stages.push(SignalPathStage {
                name: "RASP Synced Follower".into(),
                detail: "Zero-crossing sparse frame slip clock lock to Group Clock Master".into(),
                status: SignalStageStatus::NonBitPerfect,
            });
        }
        (RaspRole::GroupFollower, RaspDriftMode::None) => {
            stages.push(SignalPathStage {
                name: "RASP Synced Follower".into(),
                detail: "Scheduled start locked to Group Clock Master (drift compensation off)"
                    .into(),
                status: SignalStageStatus::BitPerfect,
            });
        }
    }

    stages.push(SignalPathStage {
        name: format!("Hardware Output ({endpoint_label})"),
        detail: sink.device_description(),
        status: if exclusive && unity {
            SignalStageStatus::HardwareExclusive
        } else {
            SignalStageStatus::NonBitPerfect
        },
    });

    let mut path = SignalPath {
        verdict: BitPerfectVerdict::VerifiedBitPerfect,
        source_format: source_fmt,
        output_format: output_fmt,
        exclusive_mode: exclusive,
        software_volume_bypassed: unity && setup.forbid_software_volume,
        hardware_clock_rate_hz: sink.locked_sample_rate(),
        stages,
        dsp_telemetry: None,
    };
    path.enforce_bit_perfect_invariants();
    path
}

fn run_rasp_audio_thread(
    label: String,
    factory: RaspSinkFactory,
    rx: mpsc::Receiver<EngineCmd>,
    tel_tx: watch::Sender<RaspEndpointTelemetry>,
    signal_path_slot: Arc<Mutex<Option<SignalPath>>>,
    duration_ms_slot: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut active: Option<ActiveRaspStream> = None;

    loop {
        // Drain pending commands; block gently only when idle (no open DAC).
        let first_cmd = if active.is_some() {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        };

        let mut pending_cmds = Vec::new();
        if let Some(c) = first_cmd {
            pending_cmds.push(c);
            while let Ok(more) = rx.try_recv() {
                pending_cmds.push(more);
            }
        }

        for cmd in pending_cmds {
            match cmd {
                EngineCmd::Shutdown => {
                    if let Some(mut st) = active.take() {
                        let _ = st.sink.drop_immediately();
                    }
                    if let Ok(mut g) = signal_path_slot.lock() {
                        *g = None;
                    }
                    duration_ms_slot.store(0, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
                EngineCmd::Setup { setup, reply } => {
                    if let Some(mut prev) = active.take() {
                        let _ = prev.sink.drop_immediately();
                    }
                    duration_ms_slot.store(0, std::sync::atomic::Ordering::Relaxed);
                    if setup.sample_rate == 0 || setup.bit_depth == 0 || setup.channels == 0 {
                        let _ = reply.send(RaspStreamReady {
                            stream_id: setup.stream_id,
                            ok: false,
                            bit_perfect_blocked: true,
                            error: Some(format!(
                                "invalid audio format ({} Hz / {}-bit / {} ch)",
                                setup.sample_rate, setup.bit_depth, setup.channels
                            )),
                            negotiated_format: None,
                            exclusive: false,
                            unity_volume: false,
                            hw_delay_ns: 0,
                            endpoint_raw_ns: raw_monotonic_ns(),
                            signal_path: None,
                        });
                        continue;
                    }
                    let spec = AudioFormatSpec {
                        codec: setup.source_codec,
                        sample_rate: setup.sample_rate,
                        bit_depth: setup.bit_depth,
                        channels: setup.channels,
                    };
                    match factory(&spec, setup.require_exclusive) {
                        Ok(mut sink) => {
                            let hw_format = sink.negotiated_format();
                            let ch = setup.channels.max(1) as usize;
                            let wire_frame_bytes = setup.wire_pcm_format.bytes_per_sample() * ch;
                            let hw_frame_bytes = hw_format.bytes_per_sample() * ch;

                            // Prime ~24 ms of digital silence so DMA actually starts clocking
                            // before we acknowledge `StreamReady` (deferred FORMAT_ACCEPT).
                            let prime_frames =
                                ((setup.sample_rate.max(1) as u64 * 24) / 1_000).clamp(128, 4096)
                                    as usize;
                            let silence = vec![0u8; prime_frames * hw_frame_bytes];
                            if let Err(e) = sink.write_interleaved_bytes(&silence) {
                                let _ = sink.drop_immediately();
                                let _ = reply.send(RaspStreamReady {
                                    stream_id: setup.stream_id,
                                    ok: false,
                                    bit_perfect_blocked: false,
                                    error: Some(format!("DAC silence pre-roll failed: {e}")),
                                    negotiated_format: None,
                                    exclusive: false,
                                    unity_volume: false,
                                    hw_delay_ns: 0,
                                    endpoint_raw_ns: raw_monotonic_ns(),
                                    signal_path: None,
                                });
                                continue;
                            }

                            let now_ns = raw_monotonic_ns();
                            let delay_frames = sink.queued_delay_frames().unwrap_or(prime_frames as u64);
                            let hw_delay_ns = ((delay_frames as u128 * 1_000_000_000)
                                / setup.sample_rate.max(1) as u128)
                                as u64;
                            let exclusive = sink.is_verified_exclusive();
                            let unity = sink.is_unity_volume();
                            let sp = build_rasp_signal_path(&setup, sink.as_ref(), &label);
                            if let Ok(mut g) = signal_path_slot.lock() {
                                *g = Some(sp.clone());
                            }
                            duration_ms_slot
                                .store(setup.duration_ms, std::sync::atomic::Ordering::Relaxed);

                            let stream_id = setup.stream_id;
                            let static_offset_ns = setup.static_offset_ns;
                            let mut st = ActiveRaspStream {
                                setup,
                                sink,
                                hw_format,
                                wire_frame_bytes,
                                hw_frame_bytes,
                                mode: PlayMode::ClockingSilence,
                                static_offset_ns,
                                chunks: VecDeque::with_capacity(64),
                                front_frame_offset: 0,
                                buffered_frames: 0,
                                eos_received: false,
                                source_cursor_f64: 0.0,
                                written_sample_index: 0,
                                dac_frames_written: prime_frames as u64,
                                played_sample_index: 0,
                                active_start_sample_index: 0,
                                fade_in_remaining: 0,
                                fade_in_total: 0,
                                track_boundaries: VecDeque::new(),
                                gapless_latched: false,
                                finished_latched: false,
                                pll: FollowerPllState::new(),
                                asrc: CubicHermiteAsrc::new(ch),
                                meter_analyzer: MeterAnalyzer::new(),
                                meter_prev: AudioMeterSnapshot::default(),
                                meter_delay: RaspMeterDelayQueue::new(),
                                wire_slice_buf: Vec::with_capacity(8192),
                                hw_slice_buf: Vec::with_capacity(8192),
                                f64_in_buf: Vec::with_capacity(4096),
                                f64_out_buf: Vec::with_capacity(4096),
                                silence_buf: silence,
                            };

                            let tel = st.build_telemetry();
                            let _ = tel_tx.send(tel);
                            active = Some(st);

                            let _ = reply.send(RaspStreamReady {
                                stream_id,
                                ok: true,
                                bit_perfect_blocked: false,
                                error: None,
                                negotiated_format: Some(hw_format),
                                exclusive,
                                unity_volume: unity,
                                hw_delay_ns,
                                endpoint_raw_ns: now_ns,
                                signal_path: Some(sp),
                            });
                        }
                        Err(err) => {
                            let blocked = matches!(err, ResonanceError::BitPerfectBlocked(_));
                            let _ = reply.send(RaspStreamReady {
                                stream_id: setup.stream_id,
                                ok: false,
                                bit_perfect_blocked: blocked,
                                error: Some(err.to_string()),
                                negotiated_format: None,
                                exclusive: false,
                                unity_volume: false,
                                hw_delay_ns: 0,
                                endpoint_raw_ns: raw_monotonic_ns(),
                                signal_path: None,
                            });
                        }
                    }
                }
                EngineCmd::Chunk(chunk) => {
                    if let Some(ref mut st) = active {
                        st.push_chunk(chunk);
                    }
                }
                EngineCmd::StartAt(start) => {
                    if let Some(ref mut st) = active
                        && st.setup.stream_id == start.stream_id
                    {
                        st.static_offset_ns = start.static_offset_ns;
                        st.active_start_sample_index = start.start_sample_index;
                        st.finished_latched = false;
                        st.pll.reset_loop();
                        st.asrc.reset();
                        st.meter_delay.reset();
                        st.mode = PlayMode::ScheduledStart {
                            start_sample_index: start.start_sample_index,
                            start_endpoint_ns: start.start_endpoint_ns,
                        };
                    }
                }
                EngineCmd::ClockAnchor(anchor) => {
                    if let Some(ref mut st) = active
                        && st.setup.stream_id == anchor.stream_id
                        && st.setup.role == RaspRole::GroupFollower
                    {
                        st.pll.anchor = Some(anchor);
                        st.static_offset_ns = anchor.static_offset_ns;
                    }
                }
                EngineCmd::Control(ctrl) => match ctrl {
                    RaspControlCmd::Pause { stream_id } => {
                        if let Some(ref mut st) = active
                            && st.setup.stream_id == stream_id
                        {
                            st.mode = PlayMode::Paused;
                            st.pll.reset_loop();
                            st.meter_delay.reset();
                            let _ = tel_tx.send(st.build_telemetry());
                        }
                    }
                    RaspControlCmd::ResumeAt {
                        stream_id,
                        sample_index,
                        start_endpoint_ns,
                        static_offset_ns,
                    } => {
                        if let Some(ref mut st) = active
                            && st.setup.stream_id == stream_id
                        {
                            st.static_offset_ns = static_offset_ns;
                            st.active_start_sample_index = sample_index;
                            st.finished_latched = false;
                            st.pll.reset_loop();
                            st.asrc.reset();
                            st.fade_in_total = ((st.setup.sample_rate as usize) * 4) / 1_000;
                            st.fade_in_remaining = st.fade_in_total;
                            st.mode = PlayMode::ScheduledStart {
                                start_sample_index: sample_index,
                                start_endpoint_ns,
                            };
                        }
                    }
                    RaspControlCmd::Flush {
                        stream_id,
                        new_sample_index,
                    } => {
                        if let Some(ref mut st) = active
                            && st.setup.stream_id == stream_id
                        {
                            st.chunks.clear();
                            st.front_frame_offset = 0;
                            st.buffered_frames = 0;
                            st.eos_received = false;
                            st.finished_latched = false;
                            st.source_cursor_f64 = new_sample_index as f64;
                            st.written_sample_index = new_sample_index;
                            st.played_sample_index = new_sample_index;
                            st.pll.reset_loop();
                            st.asrc.reset();
                            st.meter_delay.reset();
                            st.mode = PlayMode::ClockingSilence;
                        }
                    }
                    RaspControlCmd::UpdateOffset {
                        stream_id,
                        static_offset_ns,
                    } => {
                        if let Some(ref mut st) = active
                            && st.setup.stream_id == stream_id
                        {
                            st.static_offset_ns = static_offset_ns;
                            if let Some(ref mut a) = st.pll.anchor {
                                a.static_offset_ns = static_offset_ns;
                            }
                        }
                    }
                    RaspControlCmd::TrackTransition {
                        stream_id,
                        sample_index,
                        track_title,
                        duration_ms,
                    } => {
                        if let Some(ref mut st) = active
                            && st.setup.stream_id == stream_id
                        {
                            st.track_boundaries
                                .push_back((sample_index, track_title, duration_ms));
                        }
                    }
                    RaspControlCmd::StopAndRelease { stream_id } => {
                        if let Some(mut st) = active.take() {
                            if st.setup.stream_id == stream_id || stream_id == 0 {
                                let _ = st.sink.drop_immediately();
                                if let Ok(mut g) = signal_path_slot.lock() {
                                    *g = None;
                                }
                                duration_ms_slot.store(0, std::sync::atomic::Ordering::Relaxed);
                                let _ = tel_tx.send(RaspEndpointTelemetry {
                                    stream_id,
                                    endpoint_raw_ns: raw_monotonic_ns(),
                                    played_sample_index: 0,
                                    written_sample_index: 0,
                                    hw_delay_ns: 0,
                                    buffered_frames: 0,
                                    drift_ms: 0.0,
                                    active_ppm: 0.0,
                                    status: PlaybackStatus::Stopped,
                                    flags: 0,
                                    meters: AudioMeterSnapshot::default(),
                                });
                            } else {
                                active = Some(st);
                            }
                        }
                    }
                },
            }
        }

        // Pump the active hardware DAC clock (silence pre-roll, exact start splice, or audio).
        let mut release_on_error = false;
        if let Some(ref mut st) = active {
            let slice_frames = st.slice_frames();
            let sr = st.setup.sample_rate.max(1);
            let slice_ns = ((slice_frames as u128 * 1_000_000_000) / sr as u128) as i128;

            match st.mode {
                PlayMode::ClockingSilence | PlayMode::Paused => {
                    if let Err(e) = st.write_silence_frames(slice_frames) {
                        warn!(device = %label, error = %e, "RASP DAC silence pump failed");
                        release_on_error = true;
                    }
                }
                PlayMode::ScheduledStart {
                    start_sample_index,
                    start_endpoint_ns,
                } => {
                    let now_ns = raw_monotonic_ns();
                    let hw_delay_ns = st.hw_delay_ns();
                    let next_write_acoustic_ns = now_ns.saturating_add(hw_delay_ns) as i128;
                    let target_acoustic_ns =
                        (start_endpoint_ns as i128).saturating_add(st.static_offset_ns as i128);
                    let remaining_ns = target_acoustic_ns - next_write_acoustic_ns;

                    if remaining_ns > slice_ns {
                        if let Err(e) = st.write_silence_frames(slice_frames) {
                            warn!(device = %label, error = %e, "RASP pre-start silence failed");
                            release_on_error = true;
                        }
                    } else if remaining_ns > 0 {
                        let n_pad = (((remaining_ns as f64) * (sr as f64)) / 1e9).round() as usize;
                        if let Err(e) = st.write_silence_frames(n_pad) {
                            warn!(device = %label, error = %e, "RASP exact N_pad silence failed");
                            release_on_error = true;
                        } else {
                            st.seek_buffer_to(start_sample_index);
                            st.mode = PlayMode::Playing;
                            debug!(
                                device = %label,
                                n_pad,
                                start_sample_index,
                                "RASP spliced sample_index into running DAC clock"
                            );
                        }
                    } else if st.setup.role == RaspRole::SoloMaster {
                        // Solo playback has no peer endpoints to stay phase-locked with; if StartAt
                        // arrived past the nominal target due to network or scheduler jitter, begin
                        // immediately from `start_sample_index` without discarding opening samples.
                        st.seek_buffer_to(start_sample_index);
                        st.mode = PlayMode::Playing;
                        debug!(
                            device = %label,
                            late_ns = -remaining_ns,
                            start_sample_index,
                            "RASP solo start arrived past nominal target; starting intact from sample_index"
                        );
                    } else {
                        // Group playback: start instant is already slightly behind the DAC write
                        // head; skip exact elapsed frames so acoustic alignment across group
                        // members still matches on the first slice.
                        let skip_frames =
                            (((-remaining_ns as f64) * (sr as f64)) / 1e9).round() as u64;
                        st.seek_buffer_to(start_sample_index.saturating_add(skip_frames));
                        st.mode = PlayMode::Playing;
                        debug!(
                            device = %label,
                            skip_frames,
                            start_sample_index,
                            "RASP joined late start instant in phase"
                        );
                    }
                }
                PlayMode::Playing => {
                    let now_ns = raw_monotonic_ns();
                    let hw_delay = st.hw_delay_frames();
                    let ch = st.setup.channels.max(1) as usize;

                    // Keep signed acoustic position so pre-roll silence draining out of the DMA
                    // ring is not clamped to 0.0 and mistaken for a phase offset.
                    let acoustic_signed_f64 = st.source_cursor_f64 - hw_delay as f64;
                    st.played_sample_index = acoustic_signed_f64.max(0.0).round() as u64;
                    while let Some((boundary_sample, _, _)) = st.track_boundaries.front() {
                        if st.played_sample_index >= *boundary_sample {
                            if let Some((_, title, dur)) = st.track_boundaries.pop_front() {
                                st.setup.track_title = title;
                                st.setup.duration_ms = dur;
                                duration_ms_slot.store(dur, std::sync::atomic::Ordering::Relaxed);
                                st.gapless_latched = true;
                            }
                        } else {
                            break;
                        }
                    }

                    // Follower continuous clock-lock PLL against Clock Master anchor.
                    let is_follower = st.setup.role == RaspRole::GroupFollower
                        && st.setup.drift_mode != RaspDriftMode::None;
                    let start_floor = st.active_start_sample_index as f64;
                    if is_follower
                        && acoustic_signed_f64 > start_floor
                        && let Some(expected_sample) =
                            st.pll.expected_sample_at(now_ns, sr, st.static_offset_ns)
                        && expected_sample > start_floor
                    {
                        let raw_err_ms =
                            (acoustic_signed_f64 - expected_sample) * 1_000.0 / (sr as f64);
                        let slice_s = (slice_frames as f64) / (sr as f64);
                        if let Some(jump_delta_samples) = st.pll.update(raw_err_ms, slice_s, sr) {
                            if jump_delta_samples > 0.0 {
                                // Behind master: advance cursor smoothly with short fade-in.
                                let target = (st.source_cursor_f64 + jump_delta_samples)
                                    .max(0.0)
                                    .round() as u64;
                                st.seek_buffer_to(target);
                                st.fade_in_total = ((sr as usize) * 8) / 1_000;
                                st.fade_in_remaining = st.fade_in_total;
                            } else {
                                // Ahead of master: insert exact silence frames to fall back into phase.
                                let pad = (-jump_delta_samples).round().min(sr as f64) as usize;
                                let _ = st.write_silence_frames(pad);
                                st.fade_in_total = ((sr as usize) * 8) / 1_000;
                                st.fade_in_remaining = st.fade_in_total;
                            }
                        }
                    }

                    // Render next audio slice according to role & drift mode.
                    if is_follower && st.setup.drift_mode == RaspDriftMode::MicroAsrc {
                        // Top up ASRC input buffer from queued wire chunks.
                        while st.asrc.available_source_frames() < slice_frames + 16 {
                            let popped = st.pop_wire_frames(slice_frames);
                            if popped == 0 {
                                break;
                            }
                            decode_pcm_bytes_to_f64(
                                &st.wire_slice_buf,
                                st.setup.wire_pcm_format,
                                &mut st.f64_in_buf,
                            );
                            st.asrc.push_f64(&st.f64_in_buf);
                        }

                        let step = 1.0 + st.pll.active_ppm * 1e-6;
                        let (produced, consumed_f64) =
                            st.asrc.render(slice_frames, step, &mut st.f64_out_buf);
                        if produced > 0 {
                            apply_fade_in_f64(
                                &mut st.f64_out_buf,
                                ch,
                                &mut st.fade_in_remaining,
                                st.fade_in_total,
                            );
                            encode_f64_to_pcm_bytes(
                                &st.f64_out_buf,
                                st.hw_format,
                                &mut st.hw_slice_buf,
                            );
                            if let Err(e) = st.sink.write_interleaved_bytes(&st.hw_slice_buf) {
                                warn!(device = %label, error = %e, "RASP ASRC DAC write failed");
                                release_on_error = true;
                            } else {
                                st.source_cursor_f64 += consumed_f64;
                                st.written_sample_index = st.source_cursor_f64.round() as u64;
                                st.dac_frames_written =
                                    st.dac_frames_written.saturating_add(produced as u64);
                                let snap = st.meter_analyzer.analyze_interleaved_pcm_readonly(
                                    &st.hw_slice_buf,
                                    st.hw_format,
                                    st.setup.channels,
                                    sr,
                                    &st.meter_prev,
                                );
                                st.meter_prev = snap.clone();
                                st.meter_delay.push(st.written_sample_index, snap);
                            }
                        } else if st.eos_received {
                            let tail = st.hw_delay_frames().min(sr as u64) as usize;
                            let _ = st.write_silence_frames(tail);
                            st.finished_latched = true;
                            st.mode = PlayMode::ClockingSilence;
                        } else {
                            let _ = st.write_silence_frames(slice_frames);
                        }
                    } else {
                        // Pure integer path (SoloMaster, GroupMaster, or SparseZeroCrossSlip follower).
                        let popped = st.pop_wire_frames(slice_frames);
                        if popped > 0 {
                            if let Err(e) = repack_integer_pcm(
                                &st.wire_slice_buf,
                                st.setup.wire_pcm_format,
                                st.hw_format,
                                &mut st.hw_slice_buf,
                            ) {
                                warn!(device = %label, error = %e, "RASP integer repack failed");
                                release_on_error = true;
                            } else {
                                let mut out_frames = popped;
                                if is_follower
                                    && st.setup.drift_mode == RaspDriftMode::SparseZeroCrossSlip
                                {
                                    st.pll.frames_since_slip =
                                        st.pll.frames_since_slip.saturating_add(popped as u64);
                                    if st.pll.filtered_err_ms.abs() > SPARSE_SLIP_DEADBAND_MS
                                        && st.pll.frames_since_slip
                                            >= SPARSE_SLIP_MIN_COOLDOWN_FRAMES
                                    {
                                        // Positive error = ahead -> duplicate 1 frame (slow down).
                                        // Negative error = behind -> drop 1 frame (advance).
                                        let advance_source = st.pll.filtered_err_ms < 0.0;
                                        apply_sparse_integer_slip(
                                            &mut st.hw_slice_buf,
                                            st.hw_frame_bytes,
                                            st.hw_format,
                                            ch,
                                            advance_source,
                                        );
                                        out_frames = st.hw_slice_buf.len() / st.hw_frame_bytes;
                                        st.pll.frames_since_slip = 0;
                                    }
                                }
                                if let Err(e) = st.sink.write_interleaved_bytes(&st.hw_slice_buf) {
                                    warn!(device = %label, error = %e, "RASP integer DAC write failed");
                                    release_on_error = true;
                                } else {
                                    st.source_cursor_f64 += popped as f64;
                                    st.written_sample_index = st.source_cursor_f64.round() as u64;
                                    st.dac_frames_written =
                                        st.dac_frames_written.saturating_add(out_frames as u64);
                                    let snap = st.meter_analyzer.analyze_interleaved_pcm_readonly(
                                        &st.hw_slice_buf,
                                        st.hw_format,
                                        st.setup.channels,
                                        sr,
                                        &st.meter_prev,
                                    );
                                    st.meter_prev = snap.clone();
                                    st.meter_delay.push(st.written_sample_index, snap);
                                }
                            }
                        } else if st.eos_received {
                            let tail = st.hw_delay_frames().min(sr as u64) as usize;
                            let _ = st.write_silence_frames(tail);
                            st.finished_latched = true;
                            st.mode = PlayMode::ClockingSilence;
                        } else {
                            let _ = st.write_silence_frames(slice_frames);
                        }
                    }
                }
            }

            let tel = st.build_telemetry();
            let _ = tel_tx.send(tel);
        }

        if release_on_error && let Some(mut st) = active.take() {
            let _ = st.sink.drop_immediately();
            if let Ok(mut g) = signal_path_slot.lock() {
                *g = None;
            }
            let _ = tel_tx.send(RaspEndpointTelemetry {
                stream_id: st.setup.stream_id,
                endpoint_raw_ns: raw_monotonic_ns(),
                played_sample_index: st.played_sample_index,
                written_sample_index: st.written_sample_index,
                hw_delay_ns: 0,
                buffered_frames: 0,
                drift_ms: 0.0,
                active_ppm: 0.0,
                status: PlaybackStatus::Error,
                flags: 0,
                meters: AudioMeterSnapshot::default(),
            });
        }
    }
}

fn apply_fade_in_f64(
    interleaved: &mut [f64],
    channels: usize,
    remaining: &mut usize,
    total: usize,
) {
    if *remaining == 0 || total == 0 || channels == 0 {
        return;
    }
    let frames = interleaved.len() / channels;
    for f in 0..frames {
        if *remaining == 0 {
            break;
        }
        let done = total.saturating_sub(*remaining);
        let gain = (done as f64) / (total as f64);
        for c in 0..channels {
            interleaved[f * channels + c] *= gain;
        }
        *remaining -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::AudioCodec;

    fn sine_s16_pcm(frames: usize, sample_rate: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(frames * 4);
        for i in 0..frames {
            let s = ((2.0 * std::f64::consts::PI * 440.0 * i as f64 / sample_rate as f64).sin()
                * 16_000.0) as i16;
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn test_repack_integer_pcm_widening_is_bit_exact_and_blocks_narrowing() {
        let src_s16 = [0x34u8, 0x12, 0x00, 0x80]; // 0x1234, -32768
        let mut out = Vec::new();
        repack_integer_pcm(
            &src_s16,
            BitPerfectPcmFormat::S16Le,
            BitPerfectPcmFormat::S32Le,
            &mut out,
        )
        .unwrap();
        assert_eq!(out, vec![0x00, 0x00, 0x34, 0x12, 0x00, 0x00, 0x00, 0x80]);

        let err = repack_integer_pcm(
            &out,
            BitPerfectPcmFormat::S32Le,
            BitPerfectPcmFormat::S16Le,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));
    }

    #[tokio::test]
    async fn test_rasp_two_virtual_dacs_sub_ms_scheduled_start_and_crystal_drift_lock() {
        let log_master = Arc::new(Mutex::new(VirtualAcousticLog::default()));
        let log_follower = Arc::new(Mutex::new(VirtualAcousticLog::default()));

        let lm = Arc::clone(&log_master);
        let lf = Arc::clone(&log_follower);

        // Divergent DAC DMA buffers (16 ms vs 40 ms) and divergent crystals (+45 ppm vs -35 ppm).
        let master = RaspEndpointHandle::spawn_with_factory(
            "Master-DAC".into(),
            Arc::new(move |spec, _| {
                Ok(Box::new(VirtualClockSink::new(
                    spec.clone(),
                    &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S32Le],
                    45.0,
                    16,
                    true,
                    Arc::clone(&lm),
                )?))
            }),
        );
        let follower = RaspEndpointHandle::spawn_with_factory(
            "Follower-DAC".into(),
            Arc::new(move |spec, _| {
                Ok(Box::new(VirtualClockSink::new(
                    spec.clone(),
                    &[BitPerfectPcmFormat::S16Le, BitPerfectPcmFormat::S32Le],
                    -35.0,
                    40,
                    true,
                    Arc::clone(&lf),
                )?))
            }),
        );

        let sr = 48_000u32;
        let setup_master = RaspStreamSetup {
            stream_id: 1,
            sample_rate: sr,
            bit_depth: 16,
            channels: 2,
            wire_pcm_format: BitPerfectPcmFormat::S16Le,
            role: RaspRole::GroupMaster,
            drift_mode: RaspDriftMode::None,
            require_exclusive: true,
            forbid_software_volume: true,
            source_codec: AudioCodec::Flac,
            track_title: "RASP Sync Test".into(),
            duration_ms: 5_000,
            static_offset_ns: 0,
            upstream_stages: vec![],
        };
        let mut setup_follower = setup_master.clone();
        setup_follower.role = RaspRole::GroupFollower;
        setup_follower.drift_mode = RaspDriftMode::MicroAsrc;

        let ready_m = master.setup_stream(setup_master).await.unwrap();
        let ready_f = follower.setup_stream(setup_follower).await.unwrap();
        assert!(ready_m.ok && ready_f.ok);
        // Master stays verified bit-perfect; Micro-ASRC follower honestly discloses clock adaptation.
        assert_eq!(
            ready_m.signal_path.as_ref().unwrap().verdict,
            BitPerfectVerdict::VerifiedBitPerfect
        );
        assert!(
            ready_f
                .signal_path
                .as_ref()
                .unwrap()
                .verdict
                .is_non_bit_perfect()
        );

        // Pre-buffer 1.5 seconds of PCM to both endpoints.
        let chunk_frames = 960usize; // 20 ms
        let pcm_chunk = sine_s16_pcm(chunk_frames, sr);
        for i in 0..75u64 {
            let chunk = RaspAudioChunk {
                stream_id: 1,
                sample_index: i * chunk_frames as u64,
                frame_count: chunk_frames as u32,
                flags: 0,
                pcm_bytes: pcm_chunk.clone(),
            };
            master.push_chunk(chunk.clone()).unwrap();
            follower.push_chunk(chunk).unwrap();
        }

        // Schedule both to emerge at the exact same future raw monotonic timestamp (+180 ms).
        let t_start = raw_monotonic_ns() + 180_000_000;
        let start = RaspStartAt {
            stream_id: 1,
            start_sample_index: 0,
            start_endpoint_ns: t_start,
            static_offset_ns: 0,
        };
        master.start_at(start).unwrap();
        follower.start_at(start).unwrap();

        // Feed live Master ClockAnchors to follower for ~600 ms (~420 ms post-start).
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mt = master.latest_telemetry();
            if mt.status == PlaybackStatus::Playing && mt.played_sample_index > 0 {
                follower.update_anchor(RaspClockAnchor {
                    stream_id: 1,
                    anchor_endpoint_ns: mt.endpoint_raw_ns,
                    anchor_sample_index: mt.played_sample_index,
                    master_skew_ppm: 45.0,
                    static_offset_ns: 0,
                });
            }
        }

        let emerge_m = log_master.lock().unwrap().first_audio_emerge_ns.expect("master emerged");
        let emerge_f = log_follower.lock().unwrap().first_audio_emerge_ns.expect("follower emerged");
        let start_skew_us = emerge_m.abs_diff(emerge_f) as f64 / 1_000.0;
        let is_ci = std::env::var_os("CI").is_some();
        let max_start_skew_us = if is_ci { 15_000.0 } else { 1_000.0 };
        assert!(
            start_skew_us < max_start_skew_us,
            "expected <{max_start_skew_us:.0} us acoustic start skew across 16ms vs 40ms DMA DACs, got {start_skew_us:.1} us"
        );

        let ft = follower.latest_telemetry();
        let max_drift_ms = if is_ci { 8.0 } else { 1.5 };
        assert!(
            ft.drift_ms.abs() < max_drift_ms,
            "expected follower steady-state drift <{max_drift_ms:.1} ms, got {:.3} ms (active_ppm={:.1})",
            ft.drift_ms,
            ft.active_ppm
        );

        // Stop and verify both hardware DAC handles are released immediately.
        master.stop_and_release(1);
        follower.stop_and_release(1);
        let release_deadline = std::time::Instant::now() + Duration::from_millis(1_500);
        while std::time::Instant::now() < release_deadline {
            if log_master.lock().unwrap().drop_count >= 1
                && log_follower.lock().unwrap().drop_count >= 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(log_master.lock().unwrap().drop_count >= 1);
        assert!(log_follower.lock().unwrap().drop_count >= 1);

        master.shutdown();
        follower.shutdown();
    }

    #[test]
    fn test_rasp_meter_delay_queue_preserves_live_tap_and_causal_release() {
        let mut q = RaspMeterDelayQueue::new();
        let prefill = q.pop_for_acoustic_frame(0);
        assert!(
            prefill.live_hardware_tap,
            "silent pre-fill snapshot must keep live_hardware_tap=true so callers do not fall back to TrackMeterTimeline"
        );
        assert!(prefill.left_rms_db <= -59.9);

        let loud = AudioMeterSnapshot {
            left_rms_db: -8.0,
            right_rms_db: -8.0,
            live_hardware_tap: true,
            ..AudioMeterSnapshot::default()
        };
        q.push(1_024, loud);

        // Before frame 1_024 drains out of the DAC, meter stays silent.
        let before = q.pop_for_acoustic_frame(1_023);
        assert!(before.live_hardware_tap);
        assert!(before.left_rms_db <= -59.9);

        // Once frame 1_024 drains, the loud snapshot emerges.
        let at_end = q.pop_for_acoustic_frame(1_024);
        assert_eq!(at_end.left_rms_db, -8.0);

        q.reset();
        let after_reset = q.pop_for_acoustic_frame(2_000);
        assert!(after_reset.live_hardware_tap);
        assert!(after_reset.left_rms_db <= -59.9);
    }

    #[tokio::test]
    async fn test_rasp_solo_master_late_start_preserves_entire_pcm_from_frame_zero() {
        let log = Arc::new(Mutex::new(VirtualAcousticLog::default()));
        let log_for_sink = Arc::clone(&log);
        let solo = RaspEndpointHandle::spawn_with_factory(
            "Solo-DAC".into(),
            Arc::new(move |spec, _| {
                Ok(Box::new(VirtualClockSink::new(
                    spec.clone(),
                    &[BitPerfectPcmFormat::S24_3Le],
                    0.0,
                    16,
                    true,
                    Arc::clone(&log_for_sink),
                )?))
            }),
        );

        let setup = RaspStreamSetup {
            stream_id: 7,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
            wire_pcm_format: BitPerfectPcmFormat::S24_3Le,
            role: RaspRole::SoloMaster,
            drift_mode: RaspDriftMode::None,
            require_exclusive: true,
            forbid_software_volume: true,
            source_codec: AudioCodec::Wav,
            track_title: "Short Solo Clip".into(),
            duration_ms: 6,
            static_offset_ns: 0,
            upstream_stages: vec![],
        };
        let ready = solo.setup_stream(setup).await.unwrap();
        assert!(ready.ok);

        // 512 frames @ 96 kHz = 5.33 ms, every frame non-zero.
        let mut expected_pcm = Vec::with_capacity(512 * 6);
        for i in 0..512u32 {
            let l: i32 = 10_000 + (i as i32) * 37;
            let r: i32 = -10_000 - (i as i32) * 29;
            expected_pcm.extend_from_slice(&l.to_le_bytes()[..3]);
            expected_pcm.extend_from_slice(&r.to_le_bytes()[..3]);
        }

        solo.push_chunk(RaspAudioChunk {
            stream_id: 7,
            sample_index: 0,
            frame_count: 512,
            flags: resonance_protocol::rasp::CHUNK_FLAG_END_OF_STREAM,
            pcm_bytes: expected_pcm.clone(),
        })
        .unwrap();

        // Simulate StartAt arriving 50 ms behind the nominal clock (far longer than the 5.33 ms clip).
        let late_start_ns = raw_monotonic_ns().saturating_sub(50_000_000);
        solo.start_at(RaspStartAt {
            stream_id: 7,
            start_sample_index: 0,
            start_endpoint_ns: late_start_ns,
            static_offset_ns: 0,
        })
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let captured = loop {
            {
                let g = log.lock().unwrap();
                if g.captured_audio_pcm.len() >= expected_pcm.len() {
                    break g.captured_audio_pcm.clone();
                }
            }
            if std::time::Instant::now() >= deadline {
                break log.lock().unwrap().captured_audio_pcm.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert!(
            captured.len() >= expected_pcm.len(),
            "SoloMaster late StartAt must not discard opening frames: expected >= {} bytes, got {}",
            expected_pcm.len(),
            captured.len()
        );
        assert_eq!(&captured[..expected_pcm.len()], &expected_pcm[..]);

        solo.stop_and_release(7);
        solo.shutdown();
    }
}
